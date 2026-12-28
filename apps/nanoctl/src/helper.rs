//! Jobs the host program does for the interface: sharing, updates, Labs, reports and recordings.
//! It already has the network and file code, so none of that is repeated here.
use crate::setup_protocol::Hosting;
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
};

/// An answer on its way from another thread.
pub struct Job<T>(mpsc::Receiver<T>);

impl<T: Send + 'static> Job<T> {
    pub fn run(work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (send, reply) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(work());
        });
        Self(reply)
    }
    pub fn poll(&self) -> Option<T> {
        self.0.try_recv().ok()
    }
}

fn command(args: &[&str]) -> Option<Command> {
    let mut command = Command::new(crate::setup::binary()?);
    command.arg("helper").args(args).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x08000000);
    Some(command)
}

/// Run it to the end and return what it printed. Nothing if it failed.
pub fn ask(args: &[&str], input: &[u8]) -> Option<String> {
    let mut child = command(args)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    // Dropping the pipe says that this was everything.
    child.stdin.take()?.write_all(input).ok()?;
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
}

/// Records this computer's own host until `stop`. Ending the app ends it too.
pub struct Recorder(Child);

impl Recorder {
    pub fn start() -> Option<Self> {
        command(&["record"])?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()
            .map(Self)
    }

    /// Returns the saved file.
    pub fn stop(mut self) -> Option<PathBuf> {
        drop(self.0.stdin.take());
        let mut path = String::new();
        self.0.stdout.take()?.read_to_string(&mut path).ok()?;
        let saved = self.0.wait().ok()?.success();
        (saved && !path.trim().is_empty()).then(|| path.trim().into())
    }
}

/// Whether this computer can be reached, and whether that comes back after signing in.
pub fn hosting() -> Option<Hosting> {
    serde_json::from_str(&ask(&["hosting"], &[])?).ok()
}

/// Windows asks for administrator rights here. Declining counts as a failure.
pub fn share(at_sign_in: bool) -> bool {
    ask(&["share", if at_sign_in { "always" } else { "once" }], &[]).is_some()
}

pub fn stop_sharing() -> bool {
    ask(&["share", "off"], &[]).is_some()
}
