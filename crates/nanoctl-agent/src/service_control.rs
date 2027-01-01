use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use tokio::time::Instant;

// The service must wait for native capture/encoder workers to release their OS handles before a
// replacement process starts. Network setup is independently capped at five seconds, while the
// generous outer deadline covers a slow driver without making stop an unbounded wait.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_QUIET_WINDOW: Duration = Duration::from_millis(500);
// Any stop request whose wall-clock deadline lies further in the future than this bound is
// treated as clock-skewed garbage left behind across a sleep/NTP jump and cleaned up.
const MAX_STOP_REQUEST_TTL: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
struct ServiceControlPaths {
    directory: PathBuf,
    service_lock: PathBuf,
    command_lock: PathBuf,
}

impl ServiceControlPaths {
    fn default() -> Result<Self> {
        let project = ProjectDirs::from("dev", "nanoctl", "nanoctl")
            .context("operating system has no local data directory")?;
        Ok(Self::in_directory(
            project.data_local_dir().join("service-control"),
        ))
    }

    fn in_directory(directory: PathBuf) -> Self {
        Self {
            service_lock: directory.join("agent.lock"),
            command_lock: directory.join("stop-command.lock"),
            directory,
        }
    }

    fn prepare(&self) -> Result<()> {
        std::fs::create_dir_all(&self.directory).with_context(|| {
            format!(
                "cannot create service control directory {}",
                self.directory.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.directory, std::fs::Permissions::from_mode(0o700))
                .with_context(|| {
                    format!(
                        "cannot protect service control directory {}",
                        self.directory.display()
                    )
                })?;
        }
        Ok(())
    }

    fn open_lock(&self, path: &Path) -> Result<File> {
        self.prepare()?;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("cannot open service control lock {}", path.display()))
    }

    fn create_stop_request(&self, timeout: Duration) -> Result<StopRequest> {
        self.create_request(timeout, "stop")
    }

    fn create_request(&self, timeout: Duration, action: &str) -> Result<StopRequest> {
        self.prepare()?;
        let now = unix_millis();
        let deadline_millis = now.saturating_add(timeout.as_millis() as u64);
        let nonce = format!("{}-{}", std::process::id(), unix_nanos());
        let path = self
            .directory
            .join(format!("{action}-{deadline_millis}-{nonce}.request"));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("cannot publish stop request {}", path.display()))?;
        Ok(StopRequest {
            acknowledgement: path.with_extension("ack"),
            path,
            deadline_millis,
        })
    }

    fn current_stop_requests(&self) -> Result<Vec<StopRequest>> {
        self.prepare()?;
        let now = unix_millis();
        let max_deadline = now.saturating_add(MAX_STOP_REQUEST_TTL.as_millis() as u64);
        let mut current = Vec::new();
        let mut ack_files = Vec::new();
        for entry in std::fs::read_dir(&self.directory).with_context(|| {
            format!(
                "cannot inspect service control directory {}",
                self.directory.display()
            )
        })? {
            let entry = entry.context("cannot inspect service control entry")?;
            let path = entry.path();
            if is_stop_ack(&path) {
                ack_files.push(path);
                continue;
            }
            let Some(deadline_millis) = stop_request_deadline(&path) else {
                continue;
            };
            let request = StopRequest {
                acknowledgement: path.with_extension("ack"),
                path,
                deadline_millis,
            };
            if deadline_millis >= now && deadline_millis <= max_deadline {
                current.push(request);
            } else {
                request.remove()?;
            }
        }
        for ack in ack_files {
            if !ack.with_extension("request").is_file() {
                remove_if_present(&ack)?;
            }
        }
        Ok(current)
    }
}

#[derive(Debug)]
struct StopRequest {
    path: PathBuf,
    acknowledgement: PathBuf,
    deadline_millis: u64,
}

impl StopRequest {
    fn acknowledge(&self) -> Result<()> {
        if self
            .path
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("restart-"))
        {
            // Consume the request before the replacement checks for pending stops.
            std::fs::rename(&self.path, self.path.with_extension("restarting"))?;
            RESTART.store(true, Ordering::Release);
            return Ok(());
        }
        OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&self.acknowledgement)
            .with_context(|| {
                format!(
                    "cannot acknowledge service stop at {}",
                    self.acknowledgement.display()
                )
            })?;
        Ok(())
    }

    fn acknowledged(&self) -> bool {
        self.acknowledgement.is_file()
    }

    fn remove(&self) -> Result<()> {
        remove_if_present(&self.acknowledgement)?;
        remove_if_present(&self.path)
    }
}

struct StopRequestGuard {
    request: StopRequest,
    removed: bool,
}

impl StopRequestGuard {
    fn new(request: StopRequest) -> Self {
        Self {
            request,
            removed: false,
        }
    }

    fn remove(mut self) -> Result<()> {
        self.removed = true;
        self.request.remove()
    }
}

impl Drop for StopRequestGuard {
    fn drop(&mut self) {
        if !self.removed {
            let _ = self.request.remove();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockState {
    Acquired,
    Held,
}

fn try_lock(lock: &File) -> std::io::Result<LockState> {
    match lock.try_lock() {
        Ok(()) => Ok(LockState::Acquired),
        Err(std::fs::TryLockError::WouldBlock) => Ok(LockState::Held),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn write_lock_owner(lock: &mut File) {
    let _ = lock.set_len(0);
    let _ = lock.seek(SeekFrom::Start(0));
    let _ = writeln!(lock, "pid={}", std::process::id());
    let _ = writeln!(lock, "version={}", env!("CARGO_PKG_VERSION"));
    let _ = lock.flush();
}

pub(crate) struct ServiceControl {
    service_lock: File,
    paths: ServiceControlPaths,
}

impl Drop for ServiceControl {
    fn drop(&mut self) {
        let _ = self.service_lock.unlock();
    }
}

pub(crate) enum StartOutcome {
    Acquired(ServiceControl),
    AlreadyRunning,
    Stopping,
}

impl ServiceControl {
    pub(crate) fn acquire() -> Result<StartOutcome> {
        Self::acquire_with_paths(ServiceControlPaths::default()?)
    }

    fn acquire_with_paths(paths: ServiceControlPaths) -> Result<StartOutcome> {
        let mut service_lock = paths.open_lock(&paths.service_lock)?;
        if try_lock(&service_lock).context("cannot lock the nanoctl background agent")?
            == LockState::Held
        {
            return Ok(StartOutcome::AlreadyRunning);
        }
        let stop_requests = paths.current_stop_requests()?;
        if !stop_requests.is_empty() {
            for request in stop_requests {
                request.acknowledge()?;
            }
            let _ = service_lock.unlock();
            return Ok(StartOutcome::Stopping);
        }
        write_lock_owner(&mut service_lock);
        Ok(StartOutcome::Acquired(Self {
            service_lock,
            paths,
        }))
    }

    pub(crate) fn take_stop_request(&self) -> Result<bool> {
        let stop_requests = self.paths.current_stop_requests()?;
        if stop_requests.is_empty() {
            return Ok(false);
        }
        for request in stop_requests {
            request.acknowledge()?;
        }
        Ok(true)
    }

    pub(crate) async fn wait_for_stop_request(&self) -> Result<()> {
        if self.take_stop_request()? {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            match self.wait_for_stop_request_kqueue().await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "kqueue stop-request watcher failed; falling back to polling"
                    );
                }
            }
        }
        #[cfg(windows)]
        {
            match self.wait_for_stop_request_windows().await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Windows stop-request directory watcher failed; falling back to polling"
                    );
                }
            }
        }
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            if self.take_stop_request()? {
                return Ok(());
            }
        }
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_stop_request_kqueue(&self) -> Result<()> {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };
        use tokio::io::unix::AsyncFd;

        fn open_dir_watch(dir: &Path) -> std::io::Result<(AsyncFd<OwnedFd>, OwnedFd)> {
            let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "service control directory path contains NUL",
                )
            })?;
            let dir_raw = unsafe { libc::open(c_path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
            if dir_raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let dir_fd = unsafe { OwnedFd::from_raw_fd(dir_raw) };

            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let kq_fd = unsafe { OwnedFd::from_raw_fd(kq_raw) };
            if unsafe { libc::fcntl(kq_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(std::io::Error::last_os_error());
            }

            let change = libc::kevent {
                ident: dir_fd.as_raw_fd() as usize,
                filter: libc::EVFILT_VNODE,
                flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_CLEAR,
                fflags: libc::NOTE_WRITE
                    | libc::NOTE_EXTEND
                    | libc::NOTE_DELETE
                    | libc::NOTE_RENAME
                    | libc::NOTE_REVOKE,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            let rc = unsafe {
                libc::kevent(
                    kq_fd.as_raw_fd(),
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok((
                AsyncFd::with_interest(kq_fd, tokio::io::Interest::READABLE)?,
                dir_fd,
            ))
        }

        self.paths.prepare()?;
        let (mut kq, mut _dir_fd) = open_dir_watch(&self.paths.directory)?;
        // Check once after arming the watcher so a request created before registration is not missed.
        if self.take_stop_request()? {
            return Ok(());
        }

        let zero_timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let mut guard = kq.readable().await?;
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            let mut reopen = false;
            loop {
                let n = unsafe {
                    libc::kevent(
                        kq.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        &mut event,
                        1,
                        &zero_timeout,
                    )
                };
                if n <= 0 {
                    break;
                }
                if (event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE)) != 0
                {
                    reopen = true;
                }
            }
            guard.clear_ready();
            if self.take_stop_request()? {
                return Ok(());
            }
            if reopen {
                self.paths.prepare()?;
                let next = open_dir_watch(&self.paths.directory)?;
                kq = next.0;
                _dir_fd = next.1;
                if self.take_stop_request()? {
                    return Ok(());
                }
            }
        }
    }

    #[cfg(windows)]
    async fn wait_for_stop_request_windows(&self) -> Result<()> {
        use std::{ffi::c_void, os::windows::ffi::OsStrExt};

        type Handle = *mut c_void;
        const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
        const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
        const INFINITE: u32 = 0xFFFF_FFFF;
        const WAIT_OBJECT_0: u32 = 0;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn FindFirstChangeNotificationW(
                path_name: *const u16,
                watch_subtree: i32,
                notify_filter: u32,
            ) -> Handle;
            fn FindNextChangeNotification(change_handle: Handle) -> i32;
            fn FindCloseChangeNotification(change_handle: Handle) -> i32;
            fn CreateEventW(
                event_attributes: *const c_void,
                manual_reset: i32,
                initial_state: i32,
                name: *const u16,
            ) -> Handle;
            fn SetEvent(event: Handle) -> i32;
            fn WaitForMultipleObjects(
                count: u32,
                handles: *const Handle,
                wait_all: i32,
                milliseconds: u32,
            ) -> u32;
            fn CloseHandle(object: Handle) -> i32;
        }

        struct CancelEvent(usize);
        impl CancelEvent {
            fn handle(&self) -> Handle {
                self.0 as Handle
            }
            fn signal(&self) {
                unsafe {
                    let _ = SetEvent(self.handle());
                }
            }
        }
        impl Drop for CancelEvent {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.handle());
                }
            }
        }

        struct CancelOnDrop(std::sync::Arc<CancelEvent>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.signal();
            }
        }

        self.paths.prepare()?;
        let cancel_raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if cancel_raw.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let cancel = std::sync::Arc::new(CancelEvent(cancel_raw as usize));
        let _cancel_guard = CancelOnDrop(std::sync::Arc::clone(&cancel));
        let paths = self.paths.clone();

        tokio::task::spawn_blocking(move || -> Result<()> {
            let wide: Vec<u16> = paths
                .directory
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let change = unsafe {
                FindFirstChangeNotificationW(wide.as_ptr(), 0, FILE_NOTIFY_CHANGE_FILE_NAME)
            };
            if change.is_null() || change == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error().into());
            }
            struct ChangeCloser(Handle);
            impl Drop for ChangeCloser {
                fn drop(&mut self) {
                    unsafe {
                        let _ = FindCloseChangeNotification(self.0);
                    }
                }
            }
            let _change_closer = ChangeCloser(change);

            let check = || -> Result<bool> {
                let requests = paths.current_stop_requests()?;
                if requests.is_empty() {
                    return Ok(false);
                }
                for request in requests {
                    request.acknowledge()?;
                }
                Ok(true)
            };

            if check()? {
                return Ok(());
            }

            let handles = [change, cancel.handle()];
            loop {
                let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                if waited == WAIT_OBJECT_0 {
                    if unsafe { FindNextChangeNotification(change) } == 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                    if check()? {
                        return Ok(());
                    }
                } else if waited == WAIT_OBJECT_0 + 1 {
                    return Ok(());
                } else {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
        })
        .await
        .context("Windows stop-request watcher task failed")?
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StopOutcome {
    Stopped,
    AlreadyStopped,
}

// Use the existing stop watcher so Labs adds no polling to the agent.
static RESTART: AtomicBool = AtomicBool::new(false);

pub(crate) fn take_restart() -> bool {
    RESTART.swap(false, Ordering::AcqRel)
}

pub(crate) async fn apply_and_restart(apply: impl FnOnce() -> Result<()>) -> Result<bool> {
    let paths = ServiceControlPaths::default()?;
    let lock = paths.open_lock(&paths.command_lock)?;
    lock.try_lock()
        .context("another stop or restart is in progress")?;
    apply()?;
    if !service_is_running(&paths)? {
        return Ok(false);
    }
    // The app parses stdout as JSON.
    eprintln!("Restarting nanoctl...");
    let request = StopRequestGuard::new(paths.create_request(STOP_TIMEOUT, "restart")?);
    let restarting = request.request.path.with_extension("restarting");
    let deadline = Instant::now() + STOP_TIMEOUT;
    while request.request.path.exists() || restarting.exists() {
        if Instant::now() >= deadline {
            remove_if_present(&restarting)?;
            bail!("nanoctl did not confirm the restart. Check the agent log.");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(true)
}

pub(crate) fn confirm_restart() -> Result<()> {
    let paths = ServiceControlPaths::default()?;
    // The agent at the sign-in screen takes no lock, so nothing else has made this yet.
    paths.prepare()?;
    for entry in std::fs::read_dir(paths.directory)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "restarting") {
            remove_if_present(&path)?;
        }
    }
    Ok(())
}

pub(crate) async fn request_stop() -> Result<StopOutcome> {
    request_stop_with_paths(
        ServiceControlPaths::default()?,
        STOP_TIMEOUT,
        stop_legacy_service,
    )
    .await
}

async fn request_stop_with_paths<F>(
    paths: ServiceControlPaths,
    timeout: Duration,
    legacy_stop: F,
) -> Result<StopOutcome>
where
    F: FnOnce() -> Result<LegacyStopOutcome>,
{
    let command_lock = paths.open_lock(&paths.command_lock)?;
    let command_deadline = Instant::now() + timeout;
    while try_lock(&command_lock).context("cannot serialize nanoctl stop commands")?
        == LockState::Held
    {
        if Instant::now() >= command_deadline {
            bail!("timed out waiting for another nanoctl stop command")
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let request = StopRequestGuard::new(paths.create_stop_request(timeout)?);
    let initially_running = service_is_running(&paths)?;
    let legacy_outcome = if initially_running {
        LegacyStopOutcome::NotNeeded
    } else {
        legacy_stop()?
    };
    let mut observed_running = initially_running || legacy_outcome == LegacyStopOutcome::Stopped;
    let mut quiet_since = None;

    loop {
        let running = service_is_running(&paths)?;
        observed_running |= running || request.request.acknowledged();
        if running {
            quiet_since = None;
        } else {
            let quiet_started = quiet_since.get_or_insert_with(Instant::now);
            if Instant::now().duration_since(*quiet_started) >= STOP_QUIET_WINDOW {
                request.remove()?;
                let _ = command_lock.unlock();
                return Ok(if observed_running {
                    StopOutcome::Stopped
                } else {
                    StopOutcome::AlreadyStopped
                });
            }
        }
        if Instant::now() >= command_deadline || unix_millis() > request.request.deadline_millis {
            bail!("timed out waiting for the nanoctl background agent to stop")
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) fn service_is_running_default() -> Result<bool> {
    service_is_running(&ServiceControlPaths::default()?)
}

/// Whether the running host is this version. Hosts up to 3.1.0-alpha.5 do not say.
#[cfg(target_os = "macos")]
pub(crate) fn running_version_is_current() -> Result<bool> {
    let owner = std::fs::read_to_string(ServiceControlPaths::default()?.service_lock)?;
    Ok(owner
        .lines()
        .any(|line| line.strip_prefix("version=") == Some(env!("CARGO_PKG_VERSION"))))
}

fn service_is_running(paths: &ServiceControlPaths) -> Result<bool> {
    let service_lock = paths.open_lock(&paths.service_lock)?;
    let state = try_lock(&service_lock).context("cannot inspect the nanoctl background agent")?;
    if state == LockState::Acquired {
        let _ = service_lock.unlock();
    }
    Ok(state == LockState::Held)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LegacyStopOutcome {
    Stopped,
    AlreadyStopped,
    NotNeeded,
}

#[cfg(target_os = "windows")]
fn stop_legacy_service() -> Result<LegacyStopOutcome> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match windows_legacy_task_state(CREATE_NO_WINDOW)? {
        WindowsLegacyTaskState::Missing | WindowsLegacyTaskState::Stopped => {
            return Ok(LegacyStopOutcome::AlreadyStopped);
        }
        WindowsLegacyTaskState::Running => {}
    }
    let mut end = Command::new("schtasks.exe");
    end.args(["/End", "/TN", "nanoctl Agent"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if !end
        .status()
        .context("cannot stop the legacy nanoctl Scheduled Task")?
        .success()
    {
        bail!("Windows Task Scheduler rejected the legacy nanoctl stop request")
    }

    Ok(LegacyStopOutcome::Stopped)
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WindowsLegacyTaskState {
    Missing,
    Stopped,
    Running,
}

#[cfg(target_os = "windows")]
fn windows_legacy_task_state(create_no_window: u32) -> Result<WindowsLegacyTaskState> {
    use std::os::windows::process::CommandExt;

    // Numeric ScheduledTaskState values avoid localized `schtasks.exe /Query` output. Enumerating
    // tasks also distinguishes a genuinely absent task from access/query failures, which must not
    // be reported as a successful idempotent stop.
    const QUERY: &str = "$ErrorActionPreference='Stop'; try { $tasks=@(Get-ScheduledTask -ErrorAction Stop | Where-Object { $_.TaskName -eq 'nanoctl Agent' -and $_.TaskPath -eq '\\' }); if ($tasks.Count -eq 0) { exit 3 }; if (@($tasks | Where-Object { [int]$_.State -eq 4 }).Count -gt 0) { exit 4 }; exit 0 } catch { exit 2 }";
    let mut query = Command::new("powershell.exe");
    query
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            QUERY,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(create_no_window);
    let status = query
        .status()
        .context("cannot inspect the legacy nanoctl Scheduled Task")?;
    match status.code() {
        Some(0) => Ok(WindowsLegacyTaskState::Stopped),
        Some(3) => Ok(WindowsLegacyTaskState::Missing),
        Some(4) => Ok(WindowsLegacyTaskState::Running),
        _ => bail!("Windows Task Scheduler could not inspect the legacy nanoctl task"),
    }
}

#[cfg(target_os = "linux")]
fn stop_legacy_service() -> Result<LegacyStopOutcome> {
    let active = quiet_command(
        "systemctl",
        &["--user", "is-active", "--quiet", "nanoctl.service"],
    )
    .context("cannot query the legacy nanoctl systemd user service")?;
    if !active {
        return Ok(LegacyStopOutcome::AlreadyStopped);
    }
    if !quiet_command("systemctl", &["--user", "stop", "nanoctl.service"])
        .context("cannot stop the legacy nanoctl systemd user service")?
    {
        bail!("systemd did not stop the legacy nanoctl user service")
    }
    Ok(LegacyStopOutcome::Stopped)
}

#[cfg(target_os = "macos")]
fn stop_legacy_service() -> Result<LegacyStopOutcome> {
    // UID is a shell variable in zsh/bash but is not normally exported to child processes.
    // Resolve it through the platform utility instead of relying on the caller's environment.
    let uid_output = Command::new("id")
        .arg("-u")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("cannot resolve the current user for launchd service control")?;
    if !uid_output.status.success() {
        bail!("could not resolve the current user for launchd service control")
    }
    let uid = String::from_utf8(uid_output.stdout)
        .context("current launchd user id was not valid UTF-8")?;
    let uid = uid.trim();
    if uid.is_empty() || !uid.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("current launchd user id was invalid")
    }
    let target = format!("gui/{uid}/dev.nanoctl.agent");
    if !quiet_command("launchctl", &["print", &target])
        .context("cannot query the legacy nanoctl LaunchAgent")?
    {
        return Ok(LegacyStopOutcome::AlreadyStopped);
    }
    if !quiet_command("launchctl", &["bootout", &target])
        .context("cannot stop the legacy nanoctl LaunchAgent")?
        && quiet_command("launchctl", &["print", &target])
            .context("cannot re-check the legacy nanoctl LaunchAgent")?
    {
        bail!("launchd did not stop the legacy nanoctl agent")
    }
    Ok(LegacyStopOutcome::Stopped)
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn stop_legacy_service() -> Result<LegacyStopOutcome> {
    Ok(LegacyStopOutcome::AlreadyStopped)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn quiet_command(program: &str, arguments: &[&str]) -> std::io::Result<bool> {
    Ok(Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success())
}

fn is_stop_ack(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("stop-") && name.ends_with(".ack"))
}

fn stop_request_deadline(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let remainder = name
        .strip_prefix("stop-")
        .or_else(|| name.strip_prefix("restart-"))?
        .strip_suffix(".request")?;
    let (deadline, _nonce) = remainder.split_once('-')?;
    deadline.parse().ok()
}

fn remove_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot remove {}", path.display())),
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::{
        LegacyStopOutcome, ServiceControl, ServiceControlPaths, StartOutcome, StopOutcome,
        request_stop_with_paths,
    };
    use std::time::Duration;

    #[tokio::test]
    async fn wait_for_stop_request_wakes_on_stop_file_creation() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let StartOutcome::Acquired(control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("running service lock")
        else {
            panic!("service should start");
        };
        let (woke, (created, request)) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                async {
                    control
                        .wait_for_stop_request()
                        .await
                        .expect("stop watcher should succeed");
                    std::time::Instant::now()
                },
                async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let created = std::time::Instant::now();
                    let request = paths
                        .create_stop_request(Duration::from_secs(5))
                        .expect("publish stop request");
                    (created, request)
                }
            )
        })
        .await
        .expect("stop watcher should wake");

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        assert!(
            woke.duration_since(created) < Duration::from_millis(500),
            "native watcher took {:?} to wake after stop-file creation",
            woke.duration_since(created)
        );
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = (woke, created);
        assert!(request.acknowledged());
        request.remove().expect("remove stop request");
    }

    #[test]
    fn cancelling_stop_watcher_releases_service_and_runtime() {
        let (finished, completion) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let temporary = tempfile::tempdir().expect("temporary service directory");
            let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
            let StartOutcome::Acquired(control) =
                ServiceControl::acquire_with_paths(paths.clone()).expect("running service lock")
            else {
                panic!("service should start");
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("watcher runtime");
            runtime.block_on(async {
                // Poll each watcher before dropping it so native resources have been armed.
                for _ in 0..3 {
                    let mut wait = Box::pin(control.wait_for_stop_request());
                    tokio::select! {
                        biased;
                        result = &mut wait => panic!("watcher exited before cancellation: {result:?}"),
                        _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    }
                    drop(wait);
                }
            });
            drop(control);
            // Runtime shutdown waits for blocking tasks. On Windows this only completes if
            // cancellation wakes WaitForMultipleObjects and releases the native handles.
            drop(runtime);
            assert!(!super::service_is_running(&paths).expect("service lock released"));
            drop(temporary);
            finished.send(()).expect("report completed shutdown");
        });
        completion
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled watchers must not hold the runtime open");
        worker.join().expect("watcher cancellation thread");
    }

    #[tokio::test]
    async fn stop_command_requests_shutdown_and_waits_for_service_exit() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let StartOutcome::Acquired(control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("running service lock")
        else {
            panic!("service should start");
        };
        let stop = tokio::spawn(request_stop_with_paths(
            paths.clone(),
            Duration::from_secs(10),
            || Ok(LegacyStopOutcome::NotNeeded),
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if control.take_stop_request().expect("read stop request") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stop request should arrive");
        drop(control);

        assert_eq!(
            stop.await
                .expect("stop task should finish")
                .expect("stop request should succeed"),
            StopOutcome::Stopped
        );
    }

    #[tokio::test]
    async fn stop_command_is_idempotent_when_service_is_not_running() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());

        assert_eq!(
            request_stop_with_paths(paths, Duration::from_secs(2), || {
                Ok(LegacyStopOutcome::AlreadyStopped)
            })
            .await
            .expect("idempotent stop"),
            StopOutcome::AlreadyStopped
        );
    }

    #[tokio::test]
    async fn stop_command_reports_a_stopped_legacy_service_without_a_new_lock() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());

        assert_eq!(
            request_stop_with_paths(paths, Duration::from_secs(2), || {
                Ok(LegacyStopOutcome::Stopped)
            })
            .await
            .expect("legacy stop"),
            StopOutcome::Stopped
        );
    }

    #[test]
    fn service_start_honors_an_in_flight_stop_transaction() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let request = paths
            .create_stop_request(Duration::from_secs(2))
            .expect("stop request");

        assert!(matches!(
            ServiceControl::acquire_with_paths(paths).expect("service start check"),
            StartOutcome::Stopping
        ));
        assert!(request.acknowledged());
    }

    #[test]
    fn a_second_service_instance_cannot_acquire_the_agent_lock() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let StartOutcome::Acquired(_control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("first service lock")
        else {
            panic!("service should start");
        };
        assert!(matches!(
            ServiceControl::acquire_with_paths(paths).expect("duplicate start outcome"),
            StartOutcome::AlreadyRunning
        ));
    }

    #[test]
    fn stale_lock_file_left_by_dead_process_is_recovered_and_rewritten() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        paths.prepare().expect("prepare control dir");
        std::fs::write(&paths.service_lock, "pid=999999\n").expect("write stale lock");

        let StartOutcome::Acquired(control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("recover stale lock")
        else {
            panic!("stale unlocked lock file should be recovered");
        };
        drop(control);
        let owner = std::fs::read_to_string(&paths.service_lock).expect("read lock owner");
        assert_eq!(
            owner,
            format!(
                "pid={}\nversion={}\n",
                std::process::id(),
                env!("CARGO_PKG_VERSION")
            )
        );

        assert!(matches!(
            ServiceControl::acquire_with_paths(paths).expect("reacquire after clean drop"),
            StartOutcome::Acquired(_)
        ));
    }

    #[test]
    fn expired_clock_skewed_and_orphaned_stop_artifacts_are_cleaned_up() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        paths.prepare().expect("prepare control dir");

        let expired = paths.directory.join("stop-1-dead.request");
        let expired_ack = paths.directory.join("stop-1-dead.ack");
        let far_future = paths.directory.join("stop-9999999999999-skew.request");
        let orphan_ack = paths.directory.join("stop-42-orphan.ack");
        for file in [&expired, &expired_ack, &far_future, &orphan_ack] {
            std::fs::write(file, b"").expect("create stale artifact");
        }

        let StartOutcome::Acquired(_control) =
            ServiceControl::acquire_with_paths(paths).expect("acquire after cleanup")
        else {
            panic!("stale stop artifacts must not block service start");
        };
        for file in [&expired, &expired_ack, &far_future, &orphan_ack] {
            assert!(!file.exists(), "{} should be cleaned up", file.display());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_stop_request_cleans_up_its_request_and_ack_files() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let StartOutcome::Acquired(control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("running service lock")
        else {
            panic!("service should start");
        };

        let mut stop = Box::pin(request_stop_with_paths(
            paths.clone(),
            Duration::from_secs(30),
            || Ok(LegacyStopOutcome::NotNeeded),
        ));
        // Poll once to publish the request and enter the wait for the service lock.
        tokio::select! {
            biased;
            result = &mut stop => panic!("stop completed before service shutdown: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        let requests = paths
            .current_stop_requests()
            .expect("published stop request");
        assert_eq!(requests.len(), 1);
        assert!(control.take_stop_request().expect("acknowledge stop"));
        assert!(requests[0].acknowledged());

        tokio::time::advance(Duration::from_secs(30)).await;
        let result = stop.await;
        assert!(
            result.is_err(),
            "stop must time out while service holds lock"
        );
        assert!(
            !requests[0].path.exists(),
            "request must be removed on timeout"
        );
        assert!(
            !requests[0].acknowledgement.exists(),
            "ack must be removed on timeout"
        );
        drop(control);

        // No orphaned .request file should remain to block the next service start.
        assert!(matches!(
            ServiceControl::acquire_with_paths(paths).expect("restart after timed-out stop"),
            StartOutcome::Acquired(_)
        ));
    }

    #[tokio::test]
    async fn canceled_stop_request_cleans_up_unexpired_request_and_ack_files() {
        let temporary = tempfile::tempdir().expect("temporary service directory");
        let paths = ServiceControlPaths::in_directory(temporary.path().to_owned());
        let StartOutcome::Acquired(control) =
            ServiceControl::acquire_with_paths(paths.clone()).expect("running service lock")
        else {
            panic!("service should start");
        };
        let mut stop = Box::pin(request_stop_with_paths(
            paths.clone(),
            Duration::from_secs(60),
            || Ok(LegacyStopOutcome::NotNeeded),
        ));
        tokio::select! {
            biased;
            result = &mut stop => panic!("stop completed before service shutdown: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        let requests = paths
            .current_stop_requests()
            .expect("published stop request");
        assert_eq!(requests.len(), 1);
        assert!(control.take_stop_request().expect("acknowledge stop"));
        assert!(requests[0].acknowledged());

        drop(stop);

        assert!(requests[0].deadline_millis > super::unix_millis());
        assert!(
            !requests[0].path.exists(),
            "request must be removed on cancellation"
        );
        assert!(
            !requests[0].acknowledgement.exists(),
            "ack must be removed on cancellation"
        );
        drop(control);
        assert!(matches!(
            ServiceControl::acquire_with_paths(paths).expect("restart after canceled stop"),
            StartOutcome::Acquired(_)
        ));
    }
}
