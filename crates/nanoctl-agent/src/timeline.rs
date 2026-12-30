//! Shared by the host and native desktop viewer. Only use on the control/stats
//! path. Basic samples accept static names and numeric metadata, never text.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const SAMPLES: usize = 60;
static RECENT: Mutex<Option<Session>> = Mutex::new(None);

struct Timeline {
    session: Option<u32>,
    start: Instant,
    samples: VecDeque<String>,
}

impl Timeline {
    fn new(id: &str) -> Self {
        // Only the random prefix of a host-generated UUID. Never copy a peer's raw hello.
        let session = id.split_once('-').and_then(|(prefix, _)| {
            (prefix.len() == 8)
                .then(|| u32::from_str_radix(prefix, 16).ok())
                .flatten()
        });
        Self {
            session,
            start: Instant::now(),
            samples: VecDeque::with_capacity(SAMPLES),
        }
    }

    fn push(
        &mut self,
        event: &'static str,
        counters: &[(&'static str, Option<u64>)],
    ) -> serde_json::Value {
        let mut row = serde_json::json!({
            "schema": 1, "event": event, "session": self.session,
            "elapsed_ms": self.start.elapsed().as_millis() as u64,
            "epoch_ms": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        });
        for &(name, value) in counters {
            row["metrics"][name] = value.into();
        }
        if self.samples.len() == SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(row.to_string());
        row
    }
}

// A takeover can start before the old connection finishes. Give each
// connection its own handle so late samples never enter its replacement.
#[derive(Clone)]
pub struct Session(Arc<Mutex<Timeline>>);

impl Session {
    pub fn start(id: &str) -> Self {
        let session = Self(Arc::new(Mutex::new(Timeline::new(id))));
        *RECENT.lock().unwrap() = Some(session.clone());
        session
    }

    /// Return the same row for the full recorder. One sample per stats tick.
    pub fn sample(
        &self,
        event: &'static str,
        counters: &[(&'static str, Option<u64>)],
    ) -> serde_json::Value {
        self.0.lock().unwrap().push(event, counters)
    }

    pub fn report(&self) -> String {
        let history = self.0.lock().unwrap();
        if history.samples.is_empty() {
            return String::new();
        }
        let mut out =
            String::from("\n## Recent session samples (oldest first, local clock)\n\n```jsonl\n");
        for line in &history.samples {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("```\n");
        out
    }
}

pub fn report() -> String {
    RECENT
        .lock()
        .unwrap()
        .clone()
        .map_or_else(String::new, |s| s.report())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn takeover_isolates_late_samples() {
        let old = Session::start("00000001-old");
        let new = Session::start("00000002-new");
        new.sample("current", &[]);
        old.sample("late", &[]);
        assert!(!new.report().contains("late"));
        assert!(old.report().contains("late"));
    }

    #[test]
    fn keeps_last_minute_without_echoing_peer_supplied_text() {
        let mut t = Timeline::new("abcdef01-private@example.org");
        for i in 0..65 {
            t.push("viewer.video", &[("fed", Some(i)), ("rtt_ms", None)]);
        }
        assert_eq!(t.samples.len(), 60);
        let first: serde_json::Value = serde_json::from_str(&t.samples[0]).unwrap();
        assert_eq!(first["metrics"]["fed"], 5);
        assert!(first["metrics"]["rtt_ms"].is_null());
        assert_eq!(first["session"], 0xabcdef01_u32);
        assert!(!t.samples[0].contains("private"));
        assert!(Timeline::new("secret").session.is_none());
    }
}
