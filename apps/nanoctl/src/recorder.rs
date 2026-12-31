//! This computer's half of "log everything".
//!
//! While the other computer records, this one notes when each picture arrived, was decoded and was
//! drawn. Afterwards it sends those notes over, and the host saves both halves in one file. No
//! keys, text, clipboard contents or pixels are ever noted.
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::log_file;

/// Compressed, so together more than ten hours of streaming and half of what a host accepts.
/// After that the oldest part goes, because a problem is usually at the end.
const PART: u64 = 128 * 1024 * 1024;
const PARTS: usize = 4;

// Even a stalled disk cannot queue more than 16 MiB of event text.
const QUEUE: usize = 1024;
const MAX_LINE: usize = 16 * 1024;

pub struct Recording {
    id: u64,
    lines: mpsc::SyncSender<String>,
    writer: std::thread::JoinHandle<std::io::Result<Parts>>,
    dropped: u64,
    started: Instant,
    sequence: u64,
}

/// The files of one recording, oldest first. The last one is being written.
struct Parts {
    name: PathBuf,
    limit: u64,
    files: VecDeque<PathBuf>,
    made: usize,
    writer: log_file::Writer,
}

impl Parts {
    fn create(name: PathBuf, limit: u64) -> std::io::Result<Self> {
        let (path, writer) = Self::part(&name, 0)?;
        Ok(Self {
            name,
            limit,
            files: [path].into(),
            made: 1,
            writer,
        })
    }

    fn part(name: &Path, number: usize) -> std::io::Result<(PathBuf, log_file::Writer)> {
        let path = name.with_extension(format!("{number}.jsonl.gz"));
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path)?;
        Ok((path, log_file::Writer::new(file)))
    }

    fn write(&mut self, line: &str) -> std::io::Result<()> {
        let more = line.len() as u64 + 1;
        if self.writer.size() + more > self.limit {
            // Until this, everything counts as if it did not compress.
            self.writer.flush()?;
            if self.writer.size() + more > self.limit {
                self.writer.finish()?;
                let (path, writer) = Self::part(&self.name, self.made)?;
                self.files.push_back(path);
                self.made += 1;
                self.writer = writer;
                if self.files.len() > PARTS
                    && let Some(oldest) = self.files.pop_front()
                {
                    let _ = std::fs::remove_file(oldest);
                }
            }
        }
        writeln!(self.writer, "{line}")
    }
}

static ON: AtomicBool = AtomicBool::new(false);
static CURRENT: Mutex<Option<Recording>> = Mutex::new(None);
/// The last things that happened, for a debug report. Kept even while nothing is recorded.
static RECENT: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(|e| e.into_inner())
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_millis() as u64)
}

/// Whether noting something is worth the effort.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

#[cfg(test)]
fn active() -> Option<u64> {
    lock(&CURRENT).as_ref().map(|r| r.id)
}

fn folder() -> PathBuf {
    if let Some(dir) = crate::store::folder() {
        return dir.join("logs");
    }
    std::env::temp_dir()
}

/// Start noting. A reconnect repeats the start, which keeps the same file.
pub fn begin(id: u64) -> std::io::Result<()> {
    let mut current = lock(&CURRENT);
    if current.as_ref().is_some_and(|r| r.id == id) {
        return Ok(());
    }
    let dir = folder();
    std::fs::create_dir_all(&dir)?;
    // Closing the app halfway leaves a file behind that nobody will send.
    for old in std::fs::read_dir(&dir)?.flatten() {
        let ours = old.file_name().to_string_lossy().starts_with("viewer-");
        let age = old
            .metadata()
            .and_then(|m| m.modified())
            .map(|at| at.elapsed());
        if ours && age.is_ok_and(|age| age.is_ok_and(|age| age.as_secs() > 24 * 3600)) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let mut parts = Parts::create(dir.join(format!("viewer-{id}-{}", epoch_ms())), PART)?;
    let (lines, incoming) = mpsc::sync_channel::<String>(QUEUE);
    let writer = std::thread::spawn(move || {
        for line in incoming {
            parts.write(&line)?;
        }
        Ok(parts)
    });
    *current = Some(Recording {
        id,
        lines,
        writer,
        sequence: 0,
        dropped: 0,
        started: Instant::now(),
    });
    ON.store(true, Ordering::Relaxed);
    Ok(())
}

/// Detach synchronously. A delayed upload must never take the next session's file.
pub fn take() -> Option<Recording> {
    let mut current = lock(&CURRENT);
    ON.store(false, Ordering::Relaxed);
    current.take()
}

impl Recording {
    /// Drain off the UI thread. A disk error must not look like a successful save.
    pub fn finish(self) -> Option<(u64, Vec<PathBuf>)> {
        drop(self.lines);
        let mut parts = self.writer.join().ok()?.ok()?;
        let receipt = json!({
            "role": "ios", "platform": std::env::consts::OS, "event": "viewer.recording_end",
            "epoch_ms": epoch_ms(), "mono_us": self.started.elapsed().as_micros() as u64,
            "dropped_count": self.dropped, "size_limit": parts.made > PARTS
        });
        parts.write(&receipt.to_string()).ok()?;
        parts.writer.finish().ok()?;
        Some((self.id, parts.files.into()))
    }
}

fn enqueue(lines: &mpsc::SyncSender<String>, line: String) -> bool {
    line.len() <= MAX_LINE && lines.try_send(line).is_ok()
}

/// Note one event. `fields` is only built while recording.
pub fn note(event: &str, fields: impl FnOnce() -> Value) {
    if !on() {
        return;
    }
    let fields = fields();
    let mut current = lock(&CURRENT);
    let Some(recording) = current.as_mut() else {
        return;
    };
    if recording.writer.is_finished() {
        ON.store(false, Ordering::Relaxed);
        return;
    }
    recording.sequence += 1;
    let mut line = match fields {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    // Released hosts accept only the phone's role from a viewer. `platform` says what this is.
    line.insert("role".into(), "ios".into());
    line.insert("platform".into(), std::env::consts::OS.into());
    line.insert("event".into(), event.into());
    line.insert("epoch_ms".into(), epoch_ms().into());
    line.insert("seq".into(), recording.sequence.into());
    line.insert(
        "mono_us".into(),
        (recording.started.elapsed().as_micros() as u64).into(),
    );
    if !enqueue(&recording.lines, Value::Object(line).to_string()) {
        recording.dropped += 1;
    }
}

/// Remember something worth knowing after a failure.
pub fn remember(what: impl Into<String>) {
    let what = what.into();
    note("log.info", || json!({ "message": what }));
    let mut recent = lock(&RECENT);
    if recent.len() == 200 {
        recent.pop_front();
    }
    let seconds = epoch_ms() / 1000;
    recent.push_back(format!(
        "{:02}:{:02}:{:02} UTC  {what}",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    ));
}

/// This computer's part of a debug report.
pub fn report(stream: &str) -> String {
    let recent = lock(&RECENT);
    let mut out = format!(
        "# nanoctl viewer\n\nVersion: {}\nSystem: {} {}\n{stream}\n\n## Recent events\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    for line in recent.iter() {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&crate::timeline::report());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_disk_drops_instead_of_waiting_or_allocating_an_unbounded_queue() {
        let (tx, rx) = mpsc::sync_channel(1);
        assert!(!enqueue(&tx, "x".repeat(MAX_LINE + 1)));
        assert!(enqueue(&tx, "first".into()));
        assert!(!enqueue(&tx, "second".into()));
        assert_eq!(rx.recv().unwrap(), "first");
    }

    #[test]
    fn a_recording_holds_what_hosts_accept() {
        note("before", || unreachable!("nothing is recorded yet"));
        begin(41).unwrap();
        begin(41).unwrap();
        note("video.decode_complete", || json!({"decode_us": 900}));
        remember("connected");
        let (id, files) = take().unwrap().finish().unwrap();
        assert_eq!((id, active()), (41, None));
        note("after", || unreachable!("the recording ended"));
        let [path] = &files[..] else { panic!() };
        let text = log_file::read_to_string(path);
        std::fs::remove_file(path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2]["event"], "viewer.recording_end");
        assert_eq!(lines[2]["dropped_count"], 0);
        assert_eq!(lines[2]["size_limit"], false);
        assert!(lines.iter().all(|l| l["role"] == "ios"
            && l["event"].is_string()
            && l["epoch_ms"].as_u64().is_some()));
        assert_eq!(lines[0]["decode_us"], 900);
        assert!(report("").contains("connected"));
    }
    #[test]
    fn a_full_recording_keeps_its_end() {
        let dir = std::env::temp_dir().join(format!("nanoctl-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut parts = Parts::create(dir.join("viewer"), 4096).unwrap();
        for n in 0..20_000 {
            parts.write(&json!({ "n": n }).to_string()).unwrap();
        }
        parts.writer.finish().unwrap();
        assert!(parts.made > PARTS && parts.files.len() == PARTS);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), PARTS);
        let mut numbers = Vec::new();
        for file in &parts.files {
            assert!(std::fs::metadata(file).unwrap().len() <= 4096);
            for line in log_file::read_to_string(file).lines() {
                numbers.push(
                    serde_json::from_str::<Value>(line).unwrap()["n"]
                        .as_u64()
                        .unwrap(),
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(numbers.last(), Some(&19_999));
        assert!(numbers.windows(2).all(|pair| pair[1] == pair[0] + 1));
    }
}
