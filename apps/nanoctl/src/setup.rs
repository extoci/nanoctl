//! Run setup in the host process. A reply belongs to one screen only.
use crate::{
    Flow,
    Page::{self, *},
    helper,
    setup_protocol::{Account as Identity, Https as Tls, Status},
};
use std::{path::PathBuf, process::Stdio, sync::mpsc, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command};

/// The host program, which sits beside this one.
pub fn binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NANOCTL_HOST") {
        return Some(path.into());
    }
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "nanoctl.exe"
    } else {
        "nanoctl"
    };
    let sibling = exe.with_file_name(name);
    if sibling.is_file() {
        return Some(sibling);
    }
    #[cfg(debug_assertions)]
    {
        let local = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/nanoctl-agent/target/debug")
            .join(name);
        if local.is_file() {
            return Some(local);
        }
    }
    None
}

async fn query(page: Page, identity: Option<Identity>) -> Option<Status> {
    let mut cmd = Command::new(binary()?);
    cmd.arg("helper")
        .arg(match (page, &identity) {
            (Finding, _) => "find",
            (Checking, Some(_)) => "check-certificate",
            (_, Some(_)) => "certificate",
            (_, None) => "status",
        })
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    if identity.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().ok()?;
    if let Some(identity) = identity {
        child
            .stdin
            .take()?
            .write_all(&serde_json::to_vec(&identity).ok()?)
            .await
            .ok()?;
    }
    let output = child.wait_with_output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

pub struct Check {
    page: Page,
    reply: mpsc::Receiver<(Option<Status>, bool)>,
}

impl Check {
    /// Look for computers for the home screen, which has no page waiting on it.
    pub fn find() -> mpsc::Receiver<Option<Status>> {
        let (send, reply) = mpsc::channel();
        let check = Self::start(Finding, None, false);
        std::thread::spawn(move || {
            let _ = send.send(check.reply.recv().ok().and_then(|(status, _)| status));
        });
        reply
    }

    pub fn start(page: Page, identity: Option<Identity>, startup: bool) -> Self {
        let (send, reply) = mpsc::channel();
        std::thread::spawn(move || {
            let driver_present = || helper::ask(&["driver"], &[]).is_some();
            if matches!(page, Starting | Adding) {
                let status = match page {
                    Adding => Status::Driver(driver_present()),
                    _ if helper::share(startup) => Status::Started,
                    _ => Status::Failed,
                };
                let _ = send.send((Some(status), false));
                return;
            }
            let seconds = if identity.is_some() { 80 } else { 15 };
            let status = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .and_then(|rt| {
                    rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(seconds), query(page, identity))
                            .await
                            .ok()
                            .flatten()
                    })
                });
            let driver =
                matches!(status, Some(Status::Connected(_, Tls::Ready))) && driver_present();
            let _ = send.send((status, driver));
        });
        Self { page, reply }
    }

    pub fn poll(&self, f: &mut Flow) -> bool {
        if f.exit.is_some() || f.page != self.page {
            return true;
        }
        let entering = f.page == Probe && f.previous == Welcome;
        if !entering && f.age() < f.minimum_duration() {
            return false;
        }
        // Avoid flashing the loading panel for a result that arrives during the zoom.
        if entering && (1.75..2.45).contains(&f.age()) {
            return false;
        }
        let (status, driver) = match self.reply.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => (None, false),
        };
        if matches!(self.page, Checking | Certificate) {
            f.driver_present = driver;
        }
        let page = resolve(f, status);
        if page == Welcome {
            f.restart();
        } else if entering && f.age() < 1.75 {
            f.page = page;
            if page == Account {
                f.done = Some(f.changed + 1.75);
            }
        } else {
            f.go(page);
        }
        true
    }
}

fn resolve(f: &mut Flow, status: Option<Status>) -> Page {
    let checking = matches!(f.page, Checking | Certificate);
    let (identity, tls) = match status {
        Some(Status::Started) => return Sunrise,
        Some(Status::Failed) => return StartError,
        Some(Status::Driver(found)) => return if found { Ready } else { DriverHelp },
        Some(Status::Hosts(id, hosts)) => {
            if Some(&id) != f.identity.as_ref() {
                return Changed;
            }
            f.hosts = hosts;
            return if f.hosts.iter().any(|c| c.url.is_some()) {
                Home
            } else {
                Empty
            };
        }
        None => return HostError,
        Some(Status::Unavailable) => return NetworkError,
        Some(Status::Missing) if !checking => return Download,
        Some(Status::SignedOut) if !checking => return Login,
        Some(Status::Connected(id, tls)) => (id, tls),
        _ => return Changed,
    };
    if !checking {
        f.identity = Some(identity);
        return Account;
    }
    if f.identity.as_ref() != Some(&identity) {
        return Changed;
    }
    match tls {
        Tls::Disabled => Https,
        Tls::Available => Confirm,
        Tls::Ready => Locked,
        Tls::Blocked => Blocked,
        Tls::Failed => CertError,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::Preview;

    #[test]
    fn live_https_waits_for_both_the_lock_and_the_host() {
        let mut f = Flow::default();
        f.preview = Preview::Live;
        let id = Identity {
            login: "me@example.com".into(),
            dns: "desk.example.ts.net".into(),
        };
        f.identity = Some(id.clone());
        f.go(Checking);
        let (send, reply) = mpsc::channel();
        let check = Check {
            page: Checking,
            reply,
        };
        send.send((Some(Status::Connected(id.clone(), Tls::Available)), false))
            .unwrap();
        f.tick(0.7);
        assert!(!check.poll(&mut f));
        f.tick(1.71);
        assert!(check.poll(&mut f));
        assert_eq!(f.page, Confirm);
        {
            let mut cached = f.clone();
            cached.go(Checking);
            let (send, reply) = mpsc::channel();
            let check = Check {
                page: Checking,
                reply,
            };
            send.send((Some(Status::Connected(id.clone(), Tls::Ready)), true))
                .unwrap();
            cached.tick(3.5);
            assert!(check.poll(&mut cached));
            assert_eq!(cached.page, Locked);
            assert!(cached.closed.is_some() && cached.driver_present);
        }
        f.go(Certificate);
        f.tick(30.);
        assert_eq!(f.page, Certificate);
        let mut other = id;
        other.dns = "other.example.ts.net".into();
        assert_eq!(
            resolve(&mut f, Some(Status::Connected(other, Tls::Ready))),
            Changed
        );
        assert!(f.closed.is_none());
    }
}
