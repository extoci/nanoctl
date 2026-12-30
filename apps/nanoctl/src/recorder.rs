//! This computer's half of "log everything".
//!
//! While the other computer records, this one notes when each picture arrived, was decoded and was
//! drawn. Afterwards it sends those notes over, and the host saves both halves in one file. No
//! keys, text, clipboard contents or pixels are ever noted.
use serde_json::{Map, Value, json};
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Half of what a host accepts.
const LIMIT: usize = 512 * 1024 * 1024;

struct Recording {
    id: u64,
    path: PathBuf,
    lines: mpsc::Sender<String>,
    writer: std::thread::JoinHandle<()>,
    sequence: u64,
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

pub fn active() -> Option<u64> {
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
        if ours && age.is_ok_and(|age| age.is_ok_and(|age| age.as_secs() > 3600)) {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let path = dir.join(format!("viewer-{id}.jsonl"));
    let mut file = BufWriter::with_capacity(256 * 1024, File::create(&path)?);
    let (lines, incoming) = mpsc::channel::<String>();
    // The disk gets its own thread, so a slow write never holds up a picture.
    let writer = std::thread::spawn(move || {
        let mut size = 0;
        for line in incoming {
            size += line.len() + 1;
            if size > LIMIT || writeln!(file, "{line}").is_err() {
                ON.store(false, Ordering::Relaxed);
                break;
            }
        }
        let _ = file.flush();
    });
    *current = Some(Recording {
        id,
        path,
        lines,
        writer,
        sequence: 0,
    });
    ON.store(true, Ordering::Relaxed);
    Ok(())
}

/// Stop noting and return the finished file.
pub fn end() -> Option<(u64, PathBuf)> {
    ON.store(false, Ordering::Relaxed);
    let recording = lock(&CURRENT).take()?;
    drop(recording.lines);
    let _ = recording.writer.join();
    Some((recording.id, recording.path))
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
    recording.sequence += 1;
    let mut line = Map::new();
    // Released hosts accept only the phone's role from a viewer. `platform` says what this is.
    line.insert("role".into(), "ios".into());
    line.insert("platform".into(), std::env::consts::OS.into());
    line.insert("event".into(), event.into());
    line.insert("epoch_ms".into(), epoch_ms().into());
    line.insert("seq".into(), recording.sequence.into());
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    let _ = recording.lines.send(Value::Object(line).to_string());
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
    fn a_recording_holds_what_hosts_accept() {
        note("before", || unreachable!("nothing is recorded yet"));
        begin(41).unwrap();
        begin(41).unwrap();
        note("video.decode_complete", || json!({"decode_us": 900}));
        remember("connected");
        let (id, path) = end().unwrap();
        assert_eq!((id, active()), (41, None));
        note("after", || unreachable!("the recording ended"));
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l["role"] == "ios"
            && l["event"].is_string()
            && l["epoch_ms"].as_u64().is_some()));
        assert_eq!(lines[0]["decode_us"], 900);
        assert!(report("").contains("connected"));
    }
}
