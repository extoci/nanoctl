//! The one switch behind `--dangerously-log-everything`.
//!
//! A terminal holds a small switch file while it wants a recording. The agent
//! polls it, so recording starts and stops without a restart. A connected
//! phone can flip the same switch over its control channel. When recording
//! stops, the host and phone events are merged into one compressed JSONL dump.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::privacy::Scrubber;
use crate::{config::AgentConfig, log_file, tailnet::Tailnet};

const POLL: Duration = Duration::from_millis(500);
/// The terminal renews its switch file this often. A killed terminal can leave
/// the file behind, so the agent ignores it once the lease runs out.
const RENEW: Duration = Duration::from_secs(2);
const LEASE: Duration = Duration::from_secs(10);
const SNAPSHOT_EVERY: Duration = Duration::from_secs(10);
/// Give up on the phone after this long without another part of its log.
const PHONE_IDLE: Duration = Duration::from_secs(15);
const PHONE_AWAY: Duration = Duration::from_secs(60);
const DUMPS_KEPT: usize = 5;
pub const MAX_PHONE_CHUNK: usize = 1024 * 1024;
/// What one part may hold once unpacked.
const MAX_PHONE_TEXT: usize = 8 * 1024 * 1024;
/// On disk, compressed. A phone keeps a plain gigabyte, which ends up far below this.
const MAX_PHONE_BYTES: u64 = 1024 * 1024 * 1024;
/// Merging hours of events takes minutes.
const SAVE_LIMIT: Duration = Duration::from_secs(30 * 60);
/// A viewer downloads a saved recording in parts, so a dropout costs one part.
const DOWNLOAD_PART: u64 = 4 * 1024 * 1024;

/// Recordings are named by their start time in Unix milliseconds.
pub type RecordingId = u64;

#[derive(Default)]
struct Phone {
    connected: usize,
    left: Option<Instant>,
    wants: Option<RecordingId>,
    last_chunk: Option<Instant>,
    done: Option<Instant>,
}

static PHONE: Mutex<Phone> = Mutex::new(Phone {
    connected: 0,
    left: None,
    wants: None,
    last_chunk: None,
    done: None,
});
static ATTACHED: AtomicBool = AtomicBool::new(false);
/// Set from the end of a recording until its file is there.
static SAVING: AtomicBool = AtomicBool::new(false);

impl Phone {
    /// Whether the rest of the phone's log can still come.
    fn is_owed(&self, stopped: Instant) -> bool {
        let last = self.last_chunk.map_or(stopped, |at| at.max(stopped));
        if self.done.is_some_and(|at| at >= stopped) || last.elapsed() >= PHONE_IDLE {
            return false;
        }
        // It can disconnect while its log is still on the way.
        let sending = self
            .last_chunk
            .is_some_and(|at| self.done.is_none_or(|done| done < at));
        self.connected > 0 || sending
    }
}

fn phone() -> MutexGuard<'static, Phone> {
    PHONE.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn state() -> &'static watch::Sender<Option<RecordingId>> {
    static STATE: OnceLock<watch::Sender<Option<RecordingId>>> = OnceLock::new();
    STATE.get_or_init(|| watch::channel(None).0)
}

pub fn active() -> Option<RecordingId> {
    *state().borrow()
}

pub fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// A phone that understands live recording. Older apps drop the connection on
/// unknown messages, so the host only talks to phones that opted in.
pub struct PhoneLink(());

impl PhoneLink {
    pub fn new() -> Self {
        phone().connected += 1;
        Self(())
    }
}

impl Drop for PhoneLink {
    fn drop(&mut self) {
        let mut phone = phone();
        phone.connected -= 1;
        phone.left = Some(Instant::now());
    }
}

/// A phone that asked for a recording and then left cannot turn it off.
/// Allow time for a reconnect, because a dropout is worth recording.
fn phone_request() -> Option<RecordingId> {
    let mut phone = phone();
    if phone.connected == 0 && phone.left.is_some_and(|left| left.elapsed() >= PHONE_AWAY) {
        phone.wants = None;
    }
    phone.wants
}

pub fn request_from_phone(enabled: bool) {
    let mut phone = phone();
    if !enabled {
        phone.wants = None;
    } else if phone.wants.is_none() {
        phone.wants = Some(epoch_ms());
    }
}

pub fn message(recording: Option<RecordingId>) -> Value {
    json!({"type": "recording", "enabled": recording.is_some(), "recordingId": recording})
}

struct Paths {
    switch: PathBuf,
    work: PathBuf,
    dumps: PathBuf,
}

impl Paths {
    fn real() -> Result<Self> {
        let logs = crate::diagnostics::logs_directory()
            .context("this OS has no local data directory for logs")?;
        Self::in_directory(&logs)
    }

    fn in_directory(logs: &Path) -> Result<Self> {
        let paths = Self {
            switch: logs.join("recording").join("switch.json"),
            work: logs.join("recording"),
            dumps: logs.join("dumps"),
        };
        crate::diagnostics::private_directory(&paths.work)?;
        crate::diagnostics::private_directory(&paths.dumps)?;
        Ok(paths)
    }

    fn started(&self, id: RecordingId) -> PathBuf {
        self.work.join(format!("{id}.started"))
    }

    fn result(&self, id: RecordingId) -> PathBuf {
        self.work.join(format!("{id}.done"))
    }

    fn phone_log(&self, id: RecordingId) -> PathBuf {
        self.work.join(format!("{id}-phone.jsonl.gz"))
    }

    fn hold(&self, id: RecordingId, until_ms: u64) -> std::io::Result<()> {
        let temporary = self.switch.with_extension("tmp");
        std::fs::write(
            &temporary,
            json!({"id": id, "untilMs": until_ms}).to_string(),
        )?;
        std::fs::rename(&temporary, &self.switch)
    }

    /// `Err` means the file could not be read this time, not that it is off.
    fn read_switch(&self, now_ms: u64) -> Result<Option<RecordingId>> {
        let text = match std::fs::read_to_string(&self.switch) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let value: Value = serde_json::from_str(&text)?;
        let id = value["id"].as_u64().context("switch has no id")?;
        let until = value["untilMs"].as_u64().context("switch has no lease")?;
        Ok((until > now_ms).then_some(id))
    }

    fn publish(&self, id: RecordingId, result: &Value) -> std::io::Result<()> {
        let temporary = self.work.join(format!("{id}.tmp"));
        std::fs::write(&temporary, result.to_string())?;
        std::fs::rename(temporary, self.result(id))
    }

    fn clean(&self, saved: RecordingId) {
        for entry in std::fs::read_dir(&self.work)
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.path() != self.switch && entry.path() != self.result(saved) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        for old in self.dumps().into_iter().skip(DUMPS_KEPT) {
            let _ = std::fs::remove_file(old);
        }
    }

    fn read_dump(&self, id: RecordingId, from: u64) -> Result<Option<Vec<u8>>> {
        let dumps = self.dumps();
        let Some(path) = dumps.iter().find(|path| dump_id(path) == Some(id)) else {
            return Ok(None);
        };
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(from))?;
        let mut part = Vec::new();
        file.take(DOWNLOAD_PART).read_to_end(&mut part)?;
        Ok(Some(part))
    }

    fn dump(&self, id: RecordingId) -> PathBuf {
        self.dumps.join(format!("nanoctl-dump-{id}.jsonl.gz"))
    }

    /// Newest first. The names sort by time.
    fn dumps(&self) -> Vec<PathBuf> {
        let mut dumps: Vec<PathBuf> = std::fs::read_dir(&self.dumps)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| dump_id(path).is_some())
            .collect();
        dumps.sort_unstable_by(|a, b| b.cmp(a));
        dumps
    }
}

/// Earlier versions did not compress.
fn dump_id(path: &Path) -> Option<RecordingId> {
    let name = path.file_name()?.to_str()?.strip_prefix("nanoctl-dump-")?;
    name.strip_suffix(".gz")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

pub fn dumps() -> Vec<PathBuf> {
    Paths::real().map(|paths| paths.dumps()).unwrap_or_default()
}

/// The saved recordings for a viewer that wants a copy, newest first.
pub fn saved() -> Result<Value> {
    let paths = Paths::real()?;
    let recordings: Vec<Value> = paths
        .dumps()
        .iter()
        .filter_map(|path| {
            let bytes = std::fs::metadata(path).ok()?.len();
            let name = path.file_name()?.to_str()?;
            Some(json!({"id": dump_id(path)?, "name": name, "bytes": bytes}))
        })
        .collect();
    Ok(json!({"saving": SAVING.load(Ordering::Acquire), "recordings": recordings}))
}

/// Part of a saved recording. Empty at its end.
pub fn read_saved(id: RecordingId, from: u64) -> Result<Option<Vec<u8>>> {
    Paths::real()?.read_dump(id, from)
}

// ---------------------------------------------------------------------------
// Agent side
// ---------------------------------------------------------------------------

/// Follows the switch until shutdown. Runs inside the agent process.
pub async fn follow(
    config: AgentConfig,
    tailnet: Arc<dyn Tailnet>,
    mut shutdown: watch::Receiver<bool>,
) {
    let paths = match Paths::real() {
        Ok(paths) => paths,
        Err(error) => {
            tracing::warn!(%error, "live recording is unavailable");
            return;
        }
    };
    let mut current: Option<RecordingId> = None;
    let mut last_snapshot = Instant::now();
    let mut tick = tokio::time::interval(POLL);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.changed() => break,
        }
        let wanted = match paths.read_switch(epoch_ms()) {
            Ok(id) => id.or_else(phone_request),
            Err(_) => current,
        };
        match current {
            None => {
                let Some(id) = wanted else { continue };
                // A finished recording stays in the switch file until the
                // terminal removes it. Never start the same one twice.
                if paths.result(id).exists() {
                    continue;
                }
                if let Err(error) = crate::flight_recorder::enable() {
                    tracing::warn!(%error, "cannot start recording");
                    phone().wants = None;
                    continue;
                }
                let _ = std::fs::write(paths.started(id), b"");
                {
                    let mut phone = phone();
                    phone.last_chunk = None;
                    phone.done = None;
                }
                tracing::info!(target: "nanoctl::status", "Recording everything");
                crate::flight_recorder::record_json(
                    "system",
                    "recording.start",
                    json!({"id": id, "quality": serde_json::to_value(&config.quality).unwrap_or_default()}),
                );
                state().send_replace(Some(id));
                current = Some(id);
                snapshot(&tailnet);
                last_snapshot = Instant::now();
            }
            Some(id) if wanted != Some(id) => {
                SAVING.store(true, Ordering::Release);
                state().send_replace(None);
                phone().wants = None;
                finish(&paths, &config, &tailnet, id).await;
                SAVING.store(false, Ordering::Release);
                current = None;
            }
            Some(_) => {
                if last_snapshot.elapsed() >= SNAPSHOT_EVERY {
                    last_snapshot = Instant::now();
                    snapshot(&tailnet);
                }
            }
        }
    }
    state().send_replace(None);
}

/// Facts that explain a slow stream but belong to no single frame.
fn snapshot(tailnet: &Arc<dyn Tailnet>) {
    #[cfg(all(windows, feature = "media"))]
    crate::flight_recorder::record_json(
        "system",
        "system.gpu_priority",
        json!({"class": crate::windows_gpu_priority::class_name()}),
    );
    let tailnet = tailnet.clone();
    tokio::spawn(async move {
        let fields = match tailnet.paths().await {
            Ok(paths) => json!({"active_peers": paths}),
            Err(error) => json!({"error": error.to_string()}),
        };
        crate::flight_recorder::record_json("network", "network.tailscale_path", fields);
    });
}

async fn finish(paths: &Paths, config: &AgentConfig, tailnet: &Arc<dyn Tailnet>, id: RecordingId) {
    let stopped = Instant::now();
    let ended_ms = epoch_ms();
    // Close the host recording first. Uploading must not disturb what it measured.
    let _ = tokio::task::spawn_blocking(crate::flight_recorder::shutdown).await;
    while phone().is_owed(stopped) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let node = tailnet.status().await.unwrap_or_default();
    let report = crate::diagnostics::viewer_report(config, node).await;
    let scrubber = Scrubber::for_tailnet(&**tailnet).await;
    let result = dump(paths, id, ended_ms, report, scrubber).await;
    let answer = match &result {
        Ok(path) => {
            tracing::info!(target: "nanoctl::status", path = %path.display(), "Recording saved");
            json!({"path": path})
        }
        Err(error) => {
            tracing::warn!(%error, "cannot save the recording");
            json!({"error": format!("{error:#}")})
        }
    };
    if let Err(error) = paths.publish(id, &answer) {
        tracing::warn!(%error, "cannot report the saved recording");
    }
    if result.is_ok() {
        paths.clean(id);
    }
}

async fn dump(
    paths: &Paths,
    id: RecordingId,
    ended_ms: u64,
    report: String,
    scrubber: Scrubber,
) -> Result<PathBuf> {
    let host = crate::flight_recorder::files();
    let phone = paths.phone_log(id);
    let output = paths.dump(id);
    tokio::task::spawn_blocking(move || {
        write_dump(&output, id, ended_ms, &host, &phone, &report, scrubber).map(|()| output)
    })
    .await?
}

/// The text of a request. Viewers compress it when this host says it can read that.
pub fn unpack(body: &[u8]) -> Result<String> {
    if !body.starts_with(&[0x1f, 0x8b]) {
        return Ok(std::str::from_utf8(body)?.to_owned());
    }
    let text = log_file::unblock(body, MAX_PHONE_TEXT)?.context("this part is too large")?;
    Ok(String::from_utf8(text)?)
}

/// Stores part of a phone's log. `offset_ms` turns phone time into host time.
pub fn append_phone(id: RecordingId, offset_ms: i64, done: bool, body: &str) -> Result<usize> {
    append_phone_in(&Paths::real()?, id, offset_ms, done, body)
}

fn append_phone_in(
    paths: &Paths,
    id: RecordingId,
    offset_ms: i64,
    done: bool,
    body: &str,
) -> Result<usize> {
    // The start marker exists from the first event until the dump is saved.
    if !paths.started(id).exists() {
        bail!("this recording is not open");
    }
    let mut output = Vec::with_capacity(body.len() + body.len() / 8);
    let mut accepted = 0;
    for line in body.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value = serde_json::from_str(line).context("a line is not valid JSON")?;
        let time = value["epoch_ms"]
            .as_u64()
            .context("a line has no epoch_ms")?;
        if value["role"] != "ios" || !value["event"].is_string() {
            bail!("a line is not a phone event");
        }
        let time = time.saturating_add_signed(offset_ms);
        write_with_time(&mut output, time, line.trim())?;
        accepted += 1;
    }
    let output = log_file::block(&output)?;
    let mut phone = phone();
    let path = paths.phone_log(id);
    let size = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
    if size + output.len() as u64 > MAX_PHONE_BYTES {
        bail!("the phone log is too large");
    }
    private_append(&path)?.write_all(&output)?;
    let now = Instant::now();
    phone.last_chunk = Some(now);
    if done {
        phone.done = Some(now);
    }
    Ok(accepted)
}

fn private_append(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Adds `host_ms`, the shared clock, to the front of a JSON object line.
fn write_with_time(output: &mut impl Write, host_ms: u64, line: &str) -> std::io::Result<()> {
    write!(output, "{{\"host_ms\":{host_ms},")?;
    output.write_all(&line.as_bytes()[1..])?;
    output.write_all(b"\n")
}

// ---------------------------------------------------------------------------
// Terminal side
// ---------------------------------------------------------------------------

/// Keeps the switch on until `finish`.
pub struct Switch {
    id: RecordingId,
    paths: Arc<Paths>,
    stop: Option<std::sync::mpsc::Sender<()>>,
    keeper: Option<std::thread::JoinHandle<()>>,
}

impl Switch {
    pub fn hold() -> Result<Self> {
        let paths = Arc::new(Paths::real()?);
        let id = epoch_ms();
        let lease = LEASE.as_millis() as u64;
        paths
            .hold(id, id + lease)
            .context("cannot turn on recording")?;
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let keeper = {
            let paths = paths.clone();
            std::thread::spawn(move || {
                while stopped.recv_timeout(RENEW) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    let _ = paths.hold(id, epoch_ms() + lease);
                }
                let _ = std::fs::remove_file(&paths.switch);
            })
        };
        Ok(Self {
            id,
            paths,
            stop: Some(stop),
            keeper: Some(keeper),
        })
    }

    /// Stops a recording that another process made and returns its file.
    pub async fn collect(mut self) -> Result<PathBuf> {
        drop(self.stop.take());
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
        self.wait_for_agent().await
    }

    pub async fn finish(mut self, config_path: Option<PathBuf>) -> Result<()> {
        let ended_ms = epoch_ms();
        drop(self.stop.take());
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.join();
        }
        let path = if ATTACHED.load(Ordering::Acquire) {
            println!("Saving the recording…");
            self.wait_for_agent().await?
        } else {
            // This process ran the agent, so nothing else can write the dump.
            if !self.paths.started(self.id).exists() {
                return Ok(());
            }
            let config_path = config_path.map_or_else(AgentConfig::default_path, Ok)?;
            let config = AgentConfig::load_or_default(&config_path)?;
            let report = crate::diagnostics::report(
                &config,
                Some(&config_path),
                crate::diagnostics::REPORT_LOG_LINES,
            )
            .await;
            let tailnet = crate::tailnet::real(&config.tailnet);
            let scrubber = Scrubber::for_tailnet(&*tailnet).await;
            let path = dump(&self.paths, self.id, ended_ms, report, scrubber).await?;
            self.paths.clean(self.id);
            path
        };
        println!(
            "\nRecording saved. Give this file to your coding agent:\n{}",
            path.display()
        );
        Ok(())
    }

    async fn wait_for_agent(&self) -> Result<PathBuf> {
        let result = self.paths.result(self.id);
        let started = Instant::now();
        loop {
            if let Ok(text) = std::fs::read_to_string(&result) {
                let _ = std::fs::remove_file(&result);
                let value: Value = serde_json::from_str(&text)?;
                if let Some(path) = value["path"].as_str() {
                    return Ok(path.into());
                }
                bail!(
                    "the agent could not save the recording: {}",
                    value["error"].as_str().unwrap_or("unknown error")
                );
            }
            if !self.paths.started(self.id).exists() {
                bail!("the running agent did not record. Restart nanoctl once, then try again");
            }
            if started.elapsed() > SAVE_LIMIT {
                bail!("the agent did not save the recording in time");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// The computer that was watched adds what this one saw to its own recording.
///
/// `files` hold one event per line, oldest first. Released hosts only accept the phone's role, so the events
/// carry it too and name their real platform beside it.
pub async fn send(base: &str, id: RecordingId, files: &[PathBuf]) -> Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let url = format!("{base}/v1/diagnostics/client-log");
    let post = async |body: Vec<u8>| {
        let mut tries = 0;
        loop {
            tries += 1;
            let request = client
                .post(&url)
                .header("Content-Type", "text/plain; charset=utf-8")
                .body(body.clone());
            match request.send().await {
                Err(_) if tries < 4 => tokio::time::sleep(Duration::from_secs(tries)).await,
                answer => return answer,
            }
        }
    };
    // The fastest of a few round trips has the smallest clock error.
    let mut best: Option<(u64, i64)> = None;
    let mut gzip = false;
    for _ in 0..5 {
        let sent = epoch_ms();
        let answer: Value = post(Vec::new()).await?.error_for_status()?.json().await?;
        let received = epoch_ms();
        let host = answer["epochMs"].as_i64().context("no host clock")?;
        gzip = answer["gzip"] == true;
        let trip = received.saturating_sub(sent);
        if best.is_none_or(|(fastest, _)| trip < fastest) {
            best = Some((trip, host - (sent + trip / 2) as i64));
        }
    }
    let offset = best.map_or(0, |(_, offset)| offset);
    let mut files = files.iter();
    let mut reader = None;
    let limit = if gzip {
        MAX_PHONE_TEXT / 2
    } else {
        MAX_PHONE_CHUNK / 2
    };
    loop {
        let mut chunk = format!(
            "{}\n",
            json!({"recording": id, "offset_ms": offset, "done": false})
        )
        .into_bytes();
        let empty = chunk.len();
        while chunk.len() < limit {
            let Some(from) = &mut reader else {
                let Some(file) = files.next() else { break };
                reader = Some(log_file::open(file)?);
                continue;
            };
            if from.read_until(b'\n', &mut chunk)? == 0 {
                reader = None;
            }
        }
        let done = chunk.len() == empty;
        if done {
            chunk = json!({"recording": id, "offset_ms": offset, "done": true})
                .to_string()
                .into_bytes();
        }
        if gzip {
            chunk = log_file::block(&chunk)?;
        }
        post(chunk).await?.error_for_status()?;
        if done {
            return Ok(());
        }
    }
}

/// Copies the newest recording of another computer into `folder`. Waits while it is being saved.
/// `None` when that computer has none.
pub async fn fetch(base: &str, folder: &Path) -> Result<Option<PathBuf>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let get = async |path: String| {
        let mut tries = 0;
        loop {
            tries += 1;
            let part = async {
                let url = format!("{base}/v1/diagnostics/recordings{path}");
                let answer = client.get(url).send().await?.error_for_status()?;
                answer.bytes().await
            };
            match part.await {
                Err(error) if !error.is_status() && tries < 6 => {
                    tokio::time::sleep(Duration::from_secs(tries)).await;
                }
                answer => return answer,
            }
        }
    };
    let started = Instant::now();
    let list = loop {
        let list: Value = serde_json::from_slice(&get(String::new()).await?)?;
        if list["saving"] != true {
            break list;
        }
        if started.elapsed() > SAVE_LIMIT {
            bail!("the recording was not saved in time");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let Some(newest) = list["recordings"].get(0) else {
        return Ok(None);
    };
    let id = newest["id"].as_u64().context("a recording has no id")?;
    let bytes = newest["bytes"]
        .as_u64()
        .context("a recording has no size")?;
    let ending = if newest["name"]
        .as_str()
        .is_some_and(|it| it.ends_with(".gz"))
    {
        "jsonl.gz"
    } else {
        "jsonl"
    };
    let path = folder.join(format!("nanoctl-dump-{id}.{ending}"));
    // Fetching the same one twice ends with one file, and a failed copy leaves none.
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    let mut from = 0;
    loop {
        let part = get(format!("/{id}/{from}")).await?;
        if part.is_empty() {
            break;
        }
        file.write_all(&part)?;
        from += part.len() as u64;
    }
    if from != bytes {
        bail!("the recording is incomplete");
    }
    file.persist(&path)?;
    Ok(Some(path))
}

/// Records with the agent that is already running until Ctrl+C.
pub async fn attach() -> Result<()> {
    ATTACHED.store(true, Ordering::Release);
    println!("Recording everything. Play until it goes wrong, then press Ctrl+C here.");
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    tokio::select! {
        result = &mut stop => return result.context("cannot listen for Ctrl+C"),
        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
    }
    let paths = Paths::real()?;
    if let Some(id) = paths.read_switch(epoch_ms()).ok().flatten()
        && !paths.started(id).exists()
    {
        bail!(
            "the running agent is too old for live recording. Restart nanoctl once, then try again"
        );
    }
    stop.await.context("cannot listen for Ctrl+C")
}

// ---------------------------------------------------------------------------
// Dump
// ---------------------------------------------------------------------------

/// Reads one side in file order and yields `(host_ms, line)`.
struct Lines<'a> {
    files: std::slice::Iter<'a, PathBuf>,
    reader: Option<Box<dyn BufRead + Send>>,
    range: std::ops::RangeInclusive<u64>,
    stamped: bool,
}

impl<'a> Lines<'a> {
    fn new(files: &'a [PathBuf], range: std::ops::RangeInclusive<u64>, stamped: bool) -> Self {
        Self {
            files: files.iter(),
            reader: None,
            range,
            stamped,
        }
    }
}

struct Line {
    host_ms: u64,
    text: String,
    value: Value,
}

impl Line {
    fn scrub(&mut self, scrubber: &mut Scrubber) {
        if scrubber.event(&mut self.value) {
            self.text = self.value.to_string();
        }
    }
}

impl Iterator for Lines<'_> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        loop {
            let Some(reader) = &mut self.reader else {
                self.reader = log_file::open(self.files.next()?).ok();
                continue;
            };
            let mut bytes = Vec::new();
            match reader.read_until(b'\n', &mut bytes) {
                Ok(0) | Err(_) => {
                    self.reader = None;
                    continue;
                }
                Ok(_) => {}
            }
            // A crash can leave half a line at the end of a file.
            let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let key = if self.stamped { "host_ms" } else { "epoch_ms" };
            let Some(host_ms) = value[key].as_u64() else {
                continue;
            };
            // The desktop writer drains *after* the host stops. Its receipt belongs
            // to this recording-specific upload, outside the video time window.
            if self.range.contains(&host_ms)
                || (self.stamped && value["event"] == "viewer.recording_end")
            {
                let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                return Some(Line {
                    host_ms,
                    text,
                    value,
                });
            }
        }
    }
}

const README: &str = "One JSON object per line. host_ms is Unix time on the host clock for both \
sides, so sort and join on it. role ios means viewer, including desktop. Check platform. \
Read coverage first. Missing events do not prove a stage stalled. Clock alignment is approximate. \
Join host frames with video.transport: frame_id gives udp_seq, which is frame_id on the phone. \
Start with dump.summary, then dump.second (one line per second), then the events around the worst \
moments. dump.report has the setup and the normal log.";

fn write_dump(
    output: &Path,
    id: RecordingId,
    ended_ms: u64,
    host_files: &[PathBuf],
    phone_file: &Path,
    report: &str,
    mut scrubber: Scrubber,
) -> Result<()> {
    let phone_files = [phone_file.to_path_buf()];
    let mut host = Lines::new(host_files, id..=ended_ms, false).peekable();
    let mut phone = Lines::new(&phone_files, id..=ended_ms, true).peekable();
    let events = output.with_extension("events");
    let partial = output.with_extension("partial");
    let result = (|| {
        let mut summary = Summary::new(id);
        let mut writer =
            BufWriter::with_capacity(256 * 1024, log_file::Writer::new(private_append(&events)?));
        loop {
            let host_first = match (host.peek(), phone.peek()) {
                (Some(host), Some(phone)) => host.host_ms <= phone.host_ms,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if host_first {
                let mut line = host.next().unwrap();
                line.scrub(&mut scrubber);
                summary.host(line.host_ms, &line.value);
                write_with_time(&mut writer, line.host_ms, &line.text)?;
            } else {
                let mut line = phone.next().unwrap();
                line.scrub(&mut scrubber);
                if line.value["event"] == "viewer.recording_end" {
                    summary.viewer.receipt(&line.value);
                    continue;
                }
                summary.phone(line.host_ms, &line.value);
                writer.write_all(line.text.as_bytes())?;
                writer.write_all(b"\n")?;
            }
        }
        writer.flush()?;
        writer.get_mut().finish()?;

        let mut writer = BufWriter::new(log_file::Writer::new(private_append(&partial)?));
        let mut header = |value: Value| writeln!(writer, "{value}");
        header(json!({
            "event": "dump.header", "read_me": README, "version": env!("CARGO_PKG_VERSION"),
            "started_ms": id, "ended_ms": ended_ms, "has_phone_events": summary.phone_events > 0,
            "has_viewer_events": summary.phone_events > 0, "schema_version": 2,
            "privacy": "Device names, addresses and logins are replaced. One replacement always means the same one.",
        }))?;
        header(summary.summary(ended_ms))?;
        for second in summary.seconds() {
            header(second)?;
        }
        header(json!({"event": "dump.report", "markdown": scrubber.text(report)}))?;
        writer.flush()?;
        writer.get_mut().finish()?;
        drop(writer);
        std::io::copy(&mut File::open(&events)?, &mut private_append(&partial)?)?;
        std::fs::rename(&partial, output)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&events);
    let _ = std::fs::remove_file(&partial);
    result
}

#[derive(Default)]
struct Second {
    encoded: u32,
    sent_bytes: u64,
    shown: u32,
    max_encode_us: u64,
    max_rtt_ms: u64,
    target_kbps: u64,
    lost: u64,
    host_cpu_percent: Option<f64>,
    computer_cpu_percent: Option<f64>,
    viewer_cpu_percent: Option<f64>,
}

/// Use of the whole computer between two session samples, as Task Manager shows it.
fn cpu_percent(previous: &Value, now: &Value, counter: &str) -> Option<f64> {
    let passed = |a: &Value, b: &Value| b.as_u64()?.checked_sub(a.as_u64()?);
    let elapsed = passed(&previous["elapsed_ms"], &now["elapsed_ms"]).filter(|ms| *ms > 0)?;
    let used = passed(&previous["metrics"][counter], &now["metrics"][counter])?;
    let cores = now["metrics"]["cpu_cores"].as_u64().filter(|n| *n > 0)?;
    (previous["session"] == now["session"])
        .then(|| (used as f64 * 1000.0 / (elapsed * cores) as f64).round() / 10.0)
}

#[derive(Default)]
struct Coverage {
    reported_drops: u64,
    sequence_gaps: u64,
    previous: Option<u64>,
    size_limit: Option<bool>,
    platform: Option<&'static str>,
}

impl Coverage {
    fn observe(&mut self, value: &Value) {
        self.platform = match value["platform"].as_str() {
            Some("windows") => Some("windows"),
            Some("macos") => Some("macos"),
            Some("web") => Some("web"),
            _ if value["build"]["os"] == "iOS" => Some("ios"),
            _ => self.platform,
        };
        if value["event"] == "telemetry.dropped" {
            self.add_drops(value);
        }
        if let Some(seq) = value["seq"].as_u64()
            && let Some(prev) = self.previous.replace(seq)
        {
            self.sequence_gaps = self
                .sequence_gaps
                .saturating_add(seq.saturating_sub(prev).saturating_sub(1));
        }
    }

    fn add_drops(&mut self, value: &Value) {
        self.reported_drops = self
            .reported_drops
            .saturating_add(value["dropped_count"].as_u64().unwrap_or_default());
    }

    fn receipt(&mut self, value: &Value) {
        self.add_drops(value);
        self.size_limit = Some(self.size_limit.unwrap_or(false) || value["size_limit"] == true);
    }

    fn json(&self, events: u64) -> Value {
        json!({"events": events, "reported_drops": self.reported_drops,
            "sequence_gaps": self.sequence_gaps, "size_limit": self.size_limit,
            "platform": self.platform})
    }
}

struct Summary {
    host: Coverage,
    viewer: Coverage,
    start: u64,
    seconds: BTreeMap<u64, Second>,
    /// Hours of frames, so not in 64 bits.
    samples: BTreeMap<&'static str, Vec<u32>>,
    counts: BTreeMap<String, u64>,
    sent_at: Vec<u64>,
    shown_at: Vec<u64>,
    slowest: Vec<(u64, u64, u64)>,
    problems: BTreeMap<String, u64>,
    host_events: u64,
    phone_events: u64,
    host_sample: Value,
    viewer_sample: Value,
    labs: Value,
}

impl Summary {
    fn new(start: u64) -> Self {
        Self {
            start,
            host: Coverage::default(),
            viewer: Coverage::default(),
            seconds: BTreeMap::new(),
            samples: BTreeMap::new(),
            counts: BTreeMap::new(),
            sent_at: Vec::new(),
            shown_at: Vec::new(),
            slowest: Vec::new(),
            problems: BTreeMap::new(),
            host_events: 0,
            phone_events: 0,
            host_sample: Value::Null,
            viewer_sample: Value::Null,
            labs: Value::Null,
        }
    }

    fn second(&mut self, at: u64) -> &mut Second {
        self.seconds.entry((at - self.start) / 1000).or_default()
    }

    fn sample(&mut self, name: &'static str, value: &Value) -> Option<u64> {
        let value = value
            .as_u64()
            .or_else(|| value.as_f64().map(|v| v as u64))?;
        self.samples
            .entry(name)
            .or_default()
            .push(value.try_into().unwrap_or(u32::MAX));
        Some(value)
    }

    fn count(&mut self, side: &str, value: &Value) {
        let event = value["event"].as_str().unwrap_or("unknown");
        let name = match value["reason"].as_str() {
            Some(reason) => format!("{side}.{event}:{reason}"),
            None => format!("{side}.{event}"),
        };
        *self.counts.entry(name).or_default() += 1;
    }

    fn host(&mut self, at: u64, value: &Value) {
        self.host.observe(value);
        self.host_events += 1;
        self.count("host", value);
        match value["event"].as_str().unwrap_or_default() {
            "flight.header" => self.labs = value["build"]["labs"].clone(),
            "video.frame" => {
                self.sample("host_capture_wait_us", &value["capture_wait_us"]);
                self.sample("host_frame_queue_us", &value["queue_us"]);
                let encode = self.sample("host_encode_us", &value["encode_us"]);
                let second = self.second(at);
                second.encoded += 1;
                second.target_kbps = value["target_kbps"].as_u64().unwrap_or_default();
                if let Some(encode) = encode {
                    second.max_encode_us = second.max_encode_us.max(encode);
                    self.slowest
                        .push((encode, at, value["frame_id"].as_u64().unwrap_or_default()));
                    if self.slowest.len() > 1000 {
                        self.trim_slowest();
                    }
                }
            }
            "video.transport" => {
                self.sample("host_send_us", &value["send_us"]);
                self.sent_at.push(at);
                self.second(at).sent_bytes += value["bytes_sent"].as_u64().unwrap_or_default();
            }
            "adaptive.sample" => {
                self.sample("network_rtt_ms", &value["rtt_ms"]);
                self.sample("network_queue_ms", &value["queue_ms"]);
            }
            "udp.link_stats" => {
                self.second(at).lost += value["lost"].as_u64().unwrap_or_default();
            }
            "session.sample" => {
                let sample = &value["sample"];
                let previous = std::mem::replace(&mut self.host_sample, sample.clone());
                self.sample("host_memory_mb", &sample["metrics"]["memory_mb"]);
                let second = self.second(at);
                second.host_cpu_percent =
                    cpu_percent(&previous, sample, "cpu_ms").or(second.host_cpu_percent);
                second.computer_cpu_percent = cpu_percent(&previous, sample, "computer_cpu_ms")
                    .or(second.computer_cpu_percent);
            }
            "log.warn" | "log.error" => {
                let message = value["message"].as_str().unwrap_or_default().to_owned();
                *self.problems.entry(message).or_default() += 1;
            }
            _ => {}
        }
    }

    fn phone(&mut self, at: u64, value: &Value) {
        self.viewer.observe(value);
        self.phone_events += 1;
        self.count("ios", value);
        match value["event"].as_str().unwrap_or_default() {
            "video.reassembled" => {
                self.sample("ios_reassembly_us", &value["reassembly_us"]);
            }
            "video.decode_complete" => {
                self.sample("ios_decode_us", &value["decode_us"]);
            }
            "video.render_commit" => {
                self.sample("ios_wait_to_draw_us", &value["mailbox_latency_us"]);
            }
            "video.render_complete" => {
                self.shown_at.push(at);
                self.second(at).shown += 1;
            }
            "session.sample" => {
                let sample = &value["sample"];
                let previous = std::mem::replace(&mut self.viewer_sample, sample.clone());
                self.sample("ios_memory_mb", &sample["metrics"]["memory_mb"]);
                let second = self.second(at);
                second.viewer_cpu_percent =
                    cpu_percent(&previous, sample, "cpu_ms").or(second.viewer_cpu_percent);
            }
            "udp.rtt_sample" => {
                if let Some(rtt) = self.sample("ios_rtt_ms", &value["rtt_ms"]) {
                    let second = self.second(at);
                    second.max_rtt_ms = second.max_rtt_ms.max(rtt);
                }
            }
            _ => {}
        }
    }

    fn trim_slowest(&mut self) {
        self.slowest.sort_unstable_by(|a, b| b.cmp(a));
        self.slowest.truncate(20);
    }

    /// Gaps on the phone while the host kept sending. A still desktop also
    /// stops drawing, so a gap alone does not mean the video froze.
    fn freezes(&self) -> Vec<Value> {
        let mut freezes: Vec<(u64, u64, usize)> = self
            .shown_at
            .windows(2)
            .filter(|pair| pair[1].saturating_sub(pair[0]) >= 200)
            .filter_map(|pair| {
                let sent = self.sent_at.partition_point(|at| *at < pair[1])
                    - self.sent_at.partition_point(|at| *at <= pair[0]);
                (sent >= 3).then_some((pair[1] - pair[0], pair[0], sent))
            })
            .collect();
        freezes.sort_unstable_by(|a, b| b.cmp(a));
        freezes
            .into_iter()
            .take(50)
            .map(|(ms, at, sent)| json!({"host_ms": at, "ms": ms, "frames_sent_meanwhile": sent}))
            .collect()
    }

    fn summary(&mut self, ended_ms: u64) -> Value {
        self.trim_slowest();
        let timings: BTreeMap<_, _> = self
            .samples
            .iter_mut()
            .map(|(name, values)| {
                values.sort_unstable();
                let at = |percent: usize| values[(values.len() - 1) * percent / 100];
                (
                    *name,
                    json!({"p50": at(50), "p95": at(95), "p99": at(99), "max": at(100), "samples": values.len()}),
                )
            })
            .collect();
        let average = |percent: fn(&Second) -> Option<f64>| {
            let values: Vec<f64> = self.seconds.values().filter_map(percent).collect();
            (!values.is_empty())
                .then(|| (values.iter().sum::<f64>() / values.len() as f64 * 10.0).round() / 10.0)
        };
        json!({
            "event": "dump.summary",
            "labs": self.labs,
            "average_cpu_percent": {
                "host": average(|s| s.host_cpu_percent),
                "host_computer": average(|s| s.computer_cpu_percent),
                "viewer": average(|s| s.viewer_cpu_percent),
            },
            "coverage": {"host": self.host.json(self.host_events), "viewer": self.viewer.json(self.phone_events)},
            "seconds": (ended_ms.saturating_sub(self.start)) as f64 / 1000.0,
            "freezes": self.freezes(),
            "timings": timings,
            "slowest_encodes": self.slowest.iter().map(|(us, at, frame)|
                json!({"host_ms": at, "frame_id": frame, "encode_us": us})).collect::<Vec<_>>(),
            "warnings": self.problems,
            "event_counts": self.counts,
        })
    }

    fn seconds(&self) -> impl Iterator<Item = Value> + '_ {
        self.seconds.iter().map(|(second, s)| {
            json!({
                "event": "dump.second", "second": second, "host_ms": self.start + second * 1000,
                "encoded_fps": s.encoded, "shown_fps": s.shown, "sent_kbps": s.sent_bytes * 8 / 1000,
                "target_kbps": s.target_kbps, "max_encode_us": s.max_encode_us,
                "max_rtt_ms": s.max_rtt_ms, "lost_frames": s.lost,
                "host_cpu_percent": s.host_cpu_percent, "computer_cpu_percent": s.computer_cpu_percent,
                "viewer_cpu_percent": s.viewer_cpu_percent,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> (PathBuf, Paths) {
        let logs = std::env::temp_dir().join(format!("nanoctl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&logs);
        let paths = Paths::in_directory(&logs).unwrap();
        (logs, paths)
    }

    #[test]
    fn an_abandoned_switch_expires() {
        let (logs, paths) = scratch("switch");
        assert_eq!(paths.read_switch(5).unwrap(), None);
        paths.hold(7, 100).unwrap();
        assert_eq!(paths.read_switch(99).unwrap(), Some(7));
        assert_eq!(paths.read_switch(100).unwrap(), None);
        std::fs::write(&paths.switch, "{").unwrap();
        assert!(paths.read_switch(99).is_err(), "a torn read is not off");
        std::fs::remove_dir_all(logs).unwrap();
    }

    #[test]
    fn dump_merges_both_sides_on_the_host_clock_and_finds_the_freeze() {
        let (logs, paths) = scratch("dump");
        let id = 1_000_000;
        let mut host = String::from("{\"event\":\"old\",\"epoch_ms\":999999,\"role\":\"host\"}\n");
        for frame in 0..120_u64 {
            let at = id + frame * 16;
            let encode = if frame == 60 { 40_000 } else { 3_000 };
            host += &format!(
                "{{\"role\":\"host\",\"event\":\"video.frame\",\"epoch_ms\":{at},\"frame_id\":{frame},\"encode_us\":{encode},\"target_kbps\":9000}}\n{{\"role\":\"host\",\"event\":\"video.transport\",\"epoch_ms\":{at},\"frame_id\":{frame},\"bytes_sent\":1000,\"send_us\":10}}\n"
            );
        }
        // Two of eight cores for a second, then a new session starts its clock over.
        for (session, elapsed, cpu) in [(1, 1_000, 500), (1, 2_000, 2_500), (2, 1_000, 2_600)] {
            let at = id + 1_500 + cpu;
            host += &format!(
                "{{\"role\":\"host\",\"event\":\"session.sample\",\"epoch_ms\":{at},\"sample\":{{\"session\":{session},\"elapsed_ms\":{elapsed},\"metrics\":{{\"cpu_ms\":{cpu},\"cpu_cores\":8}}}}}}\n"
            );
        }
        host += "{\"role\":\"host\",\"event\":\"torn";
        let host_file = logs.join("flight-host-1.jsonl");
        std::fs::write(&host_file, host).unwrap();

        // The phone clock is 5 s ahead. It stops drawing for 800 ms, then the
        // screen goes still after the host stops sending.
        let mut phone = String::new();
        for at in (0..400)
            .step_by(16)
            .chain((1200..1900).step_by(16))
            .chain([6000])
        {
            phone += &format!(
                "{{\"role\":\"ios\",\"event\":\"video.render_complete\",\"epoch_ms\":{}}}\n",
                id + at + 5_000
            );
        }
        // The writer's terminal receipt can arrive well after the host stops.
        phone += r#"{"role":"ios","event":"viewer.recording_end","epoch_ms":1020000,"dropped_count":12,"size_limit":true}"#;
        assert!(append_phone_in(&paths, id, -5_000, false, &phone).is_err());
        std::fs::write(paths.started(id), b"").unwrap();
        assert!(append_phone_in(&paths, id, -5_000, true, &phone).unwrap() > 60);
        assert!(append_phone_in(&paths, id, 0, false, "{\"role\":\"host\"}").is_err());

        let output = paths.dump(1);
        write_dump(
            &output,
            id,
            id + 10_000,
            &[host_file],
            &paths.phone_log(id),
            "# report",
            Scrubber::default(),
        )
        .unwrap();
        let lines: Vec<Value> = log_file::read_to_string(&output)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "dump.header");
        assert_eq!(lines[0]["has_phone_events"], true);
        let summary = &lines[1];
        assert_eq!(summary["coverage"]["viewer"]["reported_drops"], 12);
        assert_eq!(summary["coverage"]["viewer"]["size_limit"], true);
        assert_eq!(summary["coverage"]["host"]["events"], 243);
        assert_eq!(summary["average_cpu_percent"]["host"], 25.0);
        assert!(summary["average_cpu_percent"]["viewer"].is_null());
        let freezes = summary["freezes"].as_array().unwrap();
        assert_eq!(
            freezes.len(),
            1,
            "a still screen is not a freeze: {freezes:?}"
        );
        assert!((800..=832).contains(&freezes[0]["ms"].as_u64().unwrap()));
        assert_eq!(summary["slowest_encodes"][0]["frame_id"], 60);
        assert_eq!(summary["timings"]["host_encode_us"]["p50"], 3_000);
        assert!(lines.iter().any(|line| line["event"] == "dump.report"));
        let events: Vec<&Value> = lines
            .iter()
            .filter(|line| line["role"].is_string())
            .collect();
        assert!(events.iter().all(|line| line["event"] != "old"));
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0]["host_ms"].as_u64() <= pair[1]["host_ms"].as_u64())
        );
        assert_eq!(std::fs::read_dir(&paths.dumps).unwrap().count(), 1);
        std::fs::remove_dir_all(logs).unwrap();
    }

    #[test]
    fn cleaning_keeps_the_newest_dumps_and_the_switch() {
        let (logs, paths) = scratch("clean");
        for id in 1..=7 {
            // As saved by an earlier version.
            std::fs::write(paths.dumps.join(format!("nanoctl-dump-{id}.jsonl")), b"").unwrap();
        }
        std::fs::write(paths.dump(8), b"abc").unwrap();
        paths.hold(9, 100).unwrap();
        std::fs::write(paths.phone_log(8), b"").unwrap();
        paths.clean(8);
        assert_eq!(paths.dumps().len(), DUMPS_KEPT);
        assert!(paths.dumps()[0].ends_with("nanoctl-dump-8.jsonl.gz"));
        assert_eq!(paths.read_dump(8, 1).unwrap().unwrap(), b"bc");
        assert_eq!(paths.read_dump(8, 3).unwrap().unwrap(), b"");
        assert!(paths.read_dump(1, 0).unwrap().is_none());
        assert!(paths.switch.exists() && !paths.phone_log(8).exists());
        std::fs::remove_dir_all(logs).unwrap();
    }
}
