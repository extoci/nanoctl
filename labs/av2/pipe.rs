//! Private binary protocol with a versioned worker beside the installed executable.
use anyhow::{Context, Result};
use std::{
    io::{Read, Write},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    time::Duration,
};

fn directory() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("missing program directory")?
        .join("av2"))
}

const EXE: &str = "nanoctl-av2-v1.exe";

pub fn installed() -> bool {
    directory().is_ok_and(|dir| {
        dir.join(EXE).is_file()
            && dir.join("solo_av2.spv").is_file()
            && dir.join("av2_tables.bin").is_file()
    })
}

pub struct Pipe {
    pub input: ChildStdin,
    pub output: ChildStdout,
    timer: mpsc::Sender<Option<Duration>>,
}

impl Pipe {
    pub fn spawn(mode: &str) -> Result<Self> {
        let dir = directory()?;
        let mut child = Command::new(dir.join(EXE))
            .arg(mode)
            .current_dir(dir)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (timer, rx) = mpsc::channel::<Option<Duration>>();
        // Kill a stuck driver even if the caller is blocked writing a large frame.
        std::thread::Builder::new()
            .name("av2-watchdog".into())
            .spawn(move || {
                let mut deadline = None;
                loop {
                    let message = match deadline {
                        Some(wait) => rx.recv_timeout(wait),
                        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match message {
                        Ok(next) => deadline = next,
                        Err(_) => break,
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            })?;
        Ok(Self {
            input,
            output,
            timer,
        })
    }

    pub fn start(&mut self, seconds: u64, header: &[u32], bytes: &[u8]) -> Result<()> {
        self.timer.send(Some(Duration::from_secs(seconds)))?;
        for value in header {
            self.input.write_all(&value.to_le_bytes())?;
        }
        self.input.write_all(bytes)?;
        Ok(())
    }

    pub fn number(&mut self) -> Result<u32> {
        let mut bytes = [0; 4];
        self.output.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn finish(&self) -> Result<()> {
        self.timer.send(None)?;
        Ok(())
    }
}
