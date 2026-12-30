//! Shared by the host and native desktop viewer. Only use on the control/stats
//! path. Basic samples accept static names and numeric metadata, never text.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const SAMPLES: usize = 60;
/// Enough frames in one tick that nothing coming out is a stall and not a quiet desktop.
const BUSY: u64 = 5;
const BEFORE: usize = 20;
const AFTER: usize = 10;

/// Stages of the video path, as what goes in, what comes out, and whether the output counter
/// starts over at every sample. A new stage only needs a line here.
const STAGES: [(&str, &str, &str, bool); 3] = [
    ("encoder", "encode_attempts", "frames_encoded", false),
    ("decoder", "fed", "decoded", false),
    ("screen", "decoded", "drawn_in_window", true),
];

/// A stage that took frames in and gave none out, with the samples around that moment.
struct Stall {
    stage: &'static str,
    samples: Vec<String>,
    /// Samples still to add, so the recovery is there too.
    open: usize,
}
static RECENT: Mutex<Option<Session>> = Mutex::new(None);

struct Timeline {
    session: Option<u32>,
    start: Instant,
    samples: VecDeque<String>,
    previous: serde_json::Value,
    /// The last stall of each stage. One that repeats cannot push out another.
    stalls: Vec<Stall>,
}

/// The stages that received frames since `previous` and finished none of them.
fn stalled<'a>(
    previous: &'a serde_json::Value,
    now: &'a serde_json::Value,
) -> impl Iterator<Item = &'static str> + 'a {
    let passed = |name: &str| now[name].as_u64()?.checked_sub(previous[name].as_u64()?);
    STAGES
        .into_iter()
        .filter(move |&(_, input, output, starts_over)| {
            let out = if starts_over {
                now[output].as_u64()
            } else {
                passed(output)
            };
            passed(input).is_some_and(|frames| frames >= BUSY) && out == Some(0)
        })
        .map(|(stage, ..)| stage)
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
            previous: serde_json::Value::Null,
            stalls: Vec::new(),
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
        let line = row.to_string();
        for stall in self.stalls.iter_mut().filter(|stall| stall.open > 0) {
            stall.samples.push(line.clone());
            stall.open -= 1;
        }
        self.samples.push_back(line);
        for stage in stalled(&self.previous, &row["metrics"]) {
            // Still the same one. The next samples are already being kept.
            if self.stalls.iter().any(|s| s.stage == stage && s.open > 0) {
                continue;
            }
            let from = self.samples.len().saturating_sub(BEFORE);
            self.stalls.retain(|stall| stall.stage != stage);
            self.stalls.push(Stall {
                stage,
                samples: self.samples.range(from..).cloned().collect(),
                open: AFTER,
            });
        }
        self.previous = row["metrics"].clone();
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
        for stall in &history.stalls {
            out.push_str("\n## Last stall: ");
            out.push_str(stall.stage);
            out.push_str(" got frames and finished none\n\n```jsonl\n");
            for line in &stall.samples {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str("```\n");
        }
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
    fn a_stall_outlives_the_rolling_minute() {
        let session = Session(Arc::new(Mutex::new(Timeline::new("00000003-x"))));
        let mut decoded = 0;
        for second in 0..300u64 {
            // The decoder gives nothing for three seconds, then catches up.
            if !(100..103).contains(&second) {
                decoded = second * 60;
            }
            session.sample(
                "viewer.video",
                &[("fed", Some(second * 60)), ("decoded", Some(decoded))],
            );
        }
        let history = session.0.lock().unwrap();
        assert_eq!(history.stalls.len(), 1);
        let stall = &history.stalls[0];
        assert_eq!(
            (stall.stage, stall.samples.len()),
            ("decoder", BEFORE + AFTER)
        );
        assert!(stall.samples[BEFORE - 1].contains("\"fed\":6000"));
        drop(history);
        assert!(session.report().contains("Last stall: decoder"));
    }

    #[test]
    fn a_quiet_desktop_and_a_restarted_pipeline_are_not_stalls() {
        let at = |fed: u64, decoded: u64, drawn: u64| serde_json::json!({"fed": fed, "decoded": decoded, "drawn_in_window": drawn});
        let none = |a, b| stalled(&a, &b).next().is_none();
        assert!(none(at(100, 100, 60), at(100, 100, 0)));
        assert!(none(at(100, 100, 1), at(102, 100, 0)));
        assert!(none(at(9000, 9000, 60), at(20, 20, 20)));
        assert!(none(serde_json::Value::Null, at(60, 0, 0)));
        let (a, b) = (at(100, 100, 60), at(160, 160, 0));
        assert_eq!(stalled(&a, &b).collect::<Vec<_>>(), ["screen"]);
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
