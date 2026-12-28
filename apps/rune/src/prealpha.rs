//! Single-file Windows test build. Only the private host is installed.
//! Run all filesystem and process operations on the setup worker.
use crate::{
    Page,
    setup_protocol::{Account, Status, TEST_PORT},
};
#[cfg(windows)]
use std::os::windows::{fs::MetadataExt, process::CommandExt};
use std::{
    fs,
    io::{self, Error},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const HOST: &[u8] = include_bytes!(env!("NANOCTL_PREALPHA_HOST"));
const OWNER: &[u8] = b"nanoctl-prealpha-v1";
const RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const ENTRY: &str = "nanoctl-prealpha";

fn root() -> io::Result<PathBuf> {
    let path =
        PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or_else(|| Error::other("no profile"))?);
    if !path.is_absolute() {
        return Err(Error::other("invalid profile"));
    }
    Ok(path.join(ENTRY))
}

pub fn installed() -> Option<(Account, bool)> {
    let dir = root().ok()?;
    let data = fs::read(dir.join("installed.json")).ok()?;
    serde_json::from_slice(&data).ok()
}

fn directory() -> io::Result<PathBuf> {
    let dir = root()?;
    match fs::create_dir(&dir) {
        Ok(()) => fs::write(dir.join(".owner"), OWNER)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            #[cfg(windows)]
            if fs::symlink_metadata(&dir)?.file_attributes() & 0x400 != 0 {
                return Err(Error::other("unexpected junction"));
            }
            if fs::read(dir.join(".owner"))? != OWNER {
                return Err(Error::other("unrecognized folder"));
            }
        }
        Err(e) => return Err(e),
    }
    Ok(dir)
}

fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, data)?;
    fs::rename(temp, path)
}

pub fn binary() -> io::Result<PathBuf> {
    let dir = directory()?;
    let host = dir.join("host.exe");
    if fs::read(&host).is_ok_and(|bytes| bytes == HOST) {
        return Ok(host);
    }
    let next = dir.join("next.exe");
    if !fs::read(&next).is_ok_and(|bytes| bytes == HOST) {
        replace(&next, HOST)?;
    }
    Ok(next)
}

fn quiet(path: &Path) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

fn startup(host: &Path, on: bool) -> io::Result<()> {
    let reg = PathBuf::from(
        std::env::var_os("SystemRoot").ok_or_else(|| Error::other("no system root"))?,
    )
    .join("System32/reg.exe");
    let mut command = quiet(&reg);
    if on {
        command.args([
            "add",
            RUN,
            "/v",
            ENTRY,
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{}\" run", host.display()),
            "/f",
        ]);
    } else {
        if !quiet(&reg)
            .args(["query", RUN, "/v", ENTRY])
            .status()?
            .success()
        {
            return Ok(());
        }
        command.args(["delete", RUN, "/v", ENTRY, "/f"]);
    }
    if !command.status()?.success() {
        return Err(Error::other("startup failed"));
    }
    Ok(())
}

fn stop(helper: &Path) -> io::Result<()> {
    if !quiet(helper).arg("stop").status()?.success() {
        return Err(Error::other("could not stop test host"));
    }
    Ok(())
}

fn ready(dir: &Path, id: &Account) -> bool {
    let url = format!("https://{}:{TEST_PORT}/", id.dns);
    fs::read_to_string(dir.join("listening")).is_ok_and(|s| s == url)
        && fs::File::options()
            .read(true)
            .write(true)
            .open(dir.join("control/agent.lock"))
            .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

fn start(dir: &Path, host: &Path, id: &Account) -> io::Result<()> {
    let _ = fs::remove_file(dir.join("listening"));
    let mut child = quiet(host).arg("run").spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if child.try_wait()?.is_some() {
            break;
        }
        if ready(dir, id) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    stop(host)?;
    Err(Error::other("host did not bind"))
}

pub fn manage(page: Page, identity: Option<Account>, on: bool) -> io::Result<Status> {
    if page == Page::Removing && !root()?.try_exists()? {
        startup(&root()?.join("host.exe"), false)?;
        return Ok(Status::Removed);
    }
    let dir = directory()?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("manage.lock"))?;
    lock.try_lock().map_err(|_| Error::other("setup is busy"))?;
    let helper = binary()?;
    let host = dir.join("host.exe");
    if page == Page::Removing {
        startup(&host, false)?;
        stop(&helper)?;
        drop(lock);
        fs::remove_dir_all(&dir)?;
        return Ok(Status::Removed);
    }
    if page == Page::Adding {
        return Ok(Status::Driver(
            quiet(&helper).arg("driver").status()?.success(),
        ));
    }
    let id = identity.ok_or_else(|| Error::other("missing account"))?;
    let previous = installed();
    if helper == host
        && ready(&dir, &id)
        && let Some((account, startup_on)) = &previous
        && account == &id
    {
        // Changing the sign-in choice must not restart the host under a viewer.
        if *startup_on != on {
            startup(&host, on)?;
            replace(
                &dir.join("installed.json"),
                &serde_json::to_vec(&(&id, on))?,
            )?;
        }
        return Ok(Status::Started);
    }
    let old = dir.join("previous.exe");
    let update = helper != host && host.exists();
    stop(&helper)?;
    if update {
        fs::rename(&host, &old)?;
    }
    let apply = || -> io::Result<()> {
        if helper != host {
            fs::rename(&helper, &host)?;
        }
        replace(&dir.join("account.json"), &serde_json::to_vec(&id)?)?;
        start(&dir, &host, &id)?;
        startup(&host, on)?;
        replace(
            &dir.join("installed.json"),
            &serde_json::to_vec(&(&id, on))?,
        )?;
        Ok(())
    };
    if let Err(error) = apply() {
        if host.is_file() {
            stop(&host)?;
        }
        if update {
            fs::rename(old, &host)?;
        }
        if let Some((account, enabled)) = previous {
            replace(&dir.join("account.json"), &serde_json::to_vec(&account)?)?;
            startup(&host, enabled)?;
            start(&dir, &host, &account)?;
        } else {
            startup(&host, false)?;
        }
        return Err(error);
    }
    let _ = fs::remove_file(old);
    Ok(Status::Started)
}

pub fn folder() -> Option<PathBuf> {
    directory().ok()
}

/// Restart the host so that it reads its settings again. Anyone connected drops for a moment.
pub fn restart(id: &Account) -> io::Result<()> {
    let dir = directory()?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("manage.lock"))?;
    lock.try_lock().map_err(|_| Error::other("setup is busy"))?;
    let host = dir.join("host.exe");
    stop(&host)?;
    start(&dir, &host, id)
}

/// What the home screen remembers. Lives in the same folder as the host, so a reset removes it.
pub fn load(name: &str) -> Option<Vec<u8>> {
    fs::read(root().ok()?.join(name)).ok()
}

pub fn save(name: &str, data: &[u8]) -> io::Result<()> {
    replace(&directory()?.join(name), data)
}

pub fn controls(root: rune::El, w: f32, h: f32, f: &crate::Flow) -> rune::El {
    use crate::{State, panel};
    use rune::{Color, TextStyle, col, el, text};
    if f.confirm_remove {
        return el().size(w, h).center().fill(Color::srgb(0x0b0b0b)).child(
            col()
                .center()
                .gap(20.)
                .child(
                    text("Reset setup?")
                        .color(Color::WHITE)
                        .font(TextStyle::new(28., 400.)),
                )
                .child(
                    text("This stops the test host and deletes its local data.")
                        .color(Color::srgb(0xcfd3de)),
                )
                .child(
                    rune::row()
                        .gap(10.)
                        .child(panel::button("Cancel", true, false))
                        .child(panel::button("Reset", false, false)),
                ),
        );
    }
    let can_remove = f.page == Page::Welcome
        || f.page == Page::StartError;
    if !can_remove || f.exit.is_some() {
        return root;
    }
    root.child(
        el().key("reset-setup")
            .size(124., 30.)
            .center()
            .absolute(w - 135., 8.)
            .role("button")
            .label("Reset setup")
            .focusable(true)
            .radius(8.)
            .hover_fill(Color::srgba(0xffffff1a))
            .child(
                text("Reset setup")
                    .font(TextStyle::new(13., 400.))
                    .color(Color::srgb(0xa9a8a5)),
            )
            .on_press(|s: &mut State| s.flow.confirm_remove = true),
    )
}
