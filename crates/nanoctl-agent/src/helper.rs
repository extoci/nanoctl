//! What the app asks of the host program. Each answer is one line of JSON or an exit code.
use crate::{
    config::AgentConfig,
    setup_protocol::{Account, Hosting},
};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum Share {
    /// Share now and after every sign-in.
    Always,
    /// Share now, until the next sign-out.
    Once,
    Off,
}

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// The Tailscale account and whether HTTPS is ready.
    Status,
    /// Like `status`. Renews a certificate the user agreed to before. Reads the account from stdin.
    CheckCertificate,
    /// Get a certificate for the account on stdin, which the user has just agreed to.
    Certificate,
    /// The user's own computers.
    Find,
    /// Whether this computer is shared.
    Hosting,
    /// Start or stop sharing this computer.
    Share { mode: Share },
    /// Read settings, or apply the original and edited values from stdin.
    Advanced {
        #[arg(long)]
        apply: bool,
    },
    /// Install the newest release, or name it.
    Update {
        #[arg(long)]
        check: bool,
    },
    /// Copy the app this belongs to into Applications and print where it went.
    #[cfg(target_os = "macos")]
    Install,
    /// Start the host again if the app was replaced by hand while it ran.
    #[cfg(target_os = "macos")]
    Refresh,
    /// Labs, after replacing the selection with the list on stdin.
    Labs {
        #[arg(long)]
        choose: bool,
    },
    /// What `nanoctl debug` prints, for this computer or one it can control.
    Report { base: Option<String> },
    /// `--dangerously-log-everything` until stdin closes.
    Record,
    /// Send what this viewer noted to the computer that was watched.
    SendRecording {
        base: String,
        id: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Copy the newest recording of another computer into a folder and print its path.
    FetchRecording { base: String, folder: PathBuf },
    /// Send the picture on this computer's clipboard to another computer's.
    #[cfg(feature = "media")]
    PushImage { base: String },
    /// Get the picture that another computer copied.
    #[cfg(feature = "media")]
    PullImage { base: String },
    /// Succeeds when the controller driver is installed.
    Driver,
}

fn account() -> Result<Account> {
    Ok(serde_json::from_reader(std::io::stdin().lock())?)
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

pub async fn run(action: Action, config_path: &Path) -> Result<()> {
    let config = AgentConfig::load_or_default(config_path)?;
    match action {
        Action::Status => print(&crate::setup::check(&config.tailnet, None).await)?,
        Action::CheckCertificate => {
            let expected = account()?;
            let known = |current: &Account| {
                current == &expected && crate::tls::previously_certified(&current.dns)
            };
            print(&crate::setup::check_account(&config.tailnet, known).await)?;
        }
        Action::Certificate => {
            print(&crate::setup::check(&config.tailnet, Some(account()?)).await)?;
        }
        Action::Find => print(&find(&config).await?)?,
        Action::Hosting => print(&hosting()?)?,
        Action::Share { mode } => share(mode, config_path).await?,
        Action::Advanced { apply } => {
            if apply {
                use crate::setup_protocol::Advanced;
                let (before, after): (Advanced, Advanced) =
                    serde_json::from_reader(std::io::stdin().lock())?;
                let save = || AgentConfig::save_advanced(config_path, before, after);
                if before.host != after.host {
                    crate::service_control::apply_and_restart(save).await?;
                } else {
                    save()?;
                }
                print(&AgentConfig::load(config_path)?.advanced())?;
            } else {
                print(&config.advanced())?;
            }
        }
        Action::Update { check: true } => {
            print(&crate::self_update::newer_release(config.service.update_channel).await?)?;
        }
        Action::Update { check: false } => {
            crate::self_update::update_from_app(config.service.update_channel).await?;
        }
        #[cfg(target_os = "macos")]
        Action::Install => println!("{}", crate::self_update::install_app().await?.display()),
        #[cfg(target_os = "macos")]
        Action::Refresh => crate::service_manager::restart_replaced_host()?,
        Action::Labs { choose } => {
            if choose {
                let ids: Vec<String> = serde_json::from_reader(std::io::stdin().lock())?;
                crate::labs::choose(&ids).await?;
            }
            print(&crate::labs::list()?)?;
        }
        Action::Report { base: Some(base) } => print!("{}", remote_report(&base).await?),
        Action::Report { base: None } => {
            let lines = crate::diagnostics::REPORT_LOG_LINES;
            print!(
                "{}",
                crate::diagnostics::report(&config, Some(config_path), lines).await
            );
        }
        Action::Record => {
            let switch = crate::recording::Switch::hold()?;
            tokio::task::spawn_blocking(|| {
                std::io::copy(&mut std::io::stdin(), &mut std::io::sink())
            })
            .await??;
            println!("{}", switch.collect().await?.display());
        }
        Action::SendRecording { base, id, files } => {
            let sent = crate::recording::send(&base, id.parse()?, &files).await;
            for file in files {
                let _ = std::fs::remove_file(file);
            }
            sent?;
        }
        Action::FetchRecording { base, folder } => {
            if let Some(path) = crate::recording::fetch(&base, &folder).await? {
                println!("{}", path.display());
            }
        }
        #[cfg(feature = "media")]
        Action::PushImage { base } => crate::clipboard_image::push(&base).await?,
        #[cfg(feature = "media")]
        Action::PullImage { base } => crate::clipboard_image::pull(&base).await?,
        Action::Driver => {
            #[cfg(all(windows, feature = "media"))]
            vigem_client::Client::connect().context("ViGEmBus unavailable")?;
            #[cfg(not(all(windows, feature = "media")))]
            bail!("no controller driver for this system");
        }
    }
    Ok(())
}

fn hosting() -> Result<Hosting> {
    let running = crate::service_control::service_is_running_default()?;
    Ok(Hosting {
        running,
        // Asking Windows takes a second, and the answer only matters while sharing is on.
        at_sign_in: running && crate::service_manager::starts_at_sign_in()?,
        set_up: running || crate::tls::certified_before(),
    })
}

async fn share(mode: Share, config_path: &Path) -> Result<()> {
    #[cfg(windows)]
    if !crate::windows_install::is_elevated() {
        // Starting the task as it is needs no permission. Changing it does.
        let started = mode != Share::Off
            && crate::service_manager::starts_at_sign_in()? == (mode == Share::Always)
            && crate::service_manager::start_unchanged_task().is_ok();
        if !started {
            let name = match mode {
                Share::Always => "always",
                Share::Once => "once",
                Share::Off => "off",
            };
            crate::windows_install::run_elevated(&["helper", "share", name])?;
        }
        return reachable(mode, config_path).await;
    }
    crate::service_manager::share(mode, config_path).await?;
    reachable(mode, config_path).await
}

/// The host program can run while Tailscale keeps it from being reached.
async fn reachable(mode: Share, config_path: &Path) -> Result<()> {
    if mode != Share::Off {
        let config = AgentConfig::load_or_default(config_path)?;
        crate::service_manager::wait_for_service_running(std::time::Duration::from_secs(15))
            .await?;
        crate::resolve_viewer_url(&config.tailnet, true).await?;
    }
    Ok(())
}

// Look for nanoctl on the user's own devices. Never follow addresses a peer
// provides or forward credentials.
async fn find(config: &AgentConfig) -> Result<crate::setup_protocol::Status> {
    use crate::{
        setup_protocol::{Computer, Status},
        tailnet,
    };
    let cli = tailnet::CliTailnet::discover(&config.tailnet)?;
    let mut status = cli.command(&["status", "--json"]).await?;
    let uid = status["Self"]["UserID"].as_u64().context("missing user")?;
    let node = tailnet::parse_status(status.clone())?;
    if let Some(peers) = status["Peer"].as_object_mut() {
        peers.retain(|_, p| p["UserID"].as_u64() == Some(uid));
    }
    let mut jobs = tokio::task::JoinSet::new();
    for peer in tailnet::parse_peers(status)?
        .into_iter()
        .filter(|p| p.tags.is_empty())
        .take(64)
    {
        if crate::tls::validate_dns_name(&peer.dns_name).is_err() {
            continue;
        }
        let Some(ip) = peer.ips.into_iter().find(|ip| ip.is_ipv4()) else {
            continue;
        };
        let mut computer = Computer {
            name: peer
                .dns_name
                .split('.')
                .next()
                .unwrap_or_default()
                .to_owned(),
            dns: peer.dns_name,
            os: peer.os,
            ip: ip.to_string(),
            url: None,
        };
        if !peer.online {
            jobs.spawn(async { computer });
            continue;
        }
        jobs.spawn(async move {
            let port = AgentConfig::default().tailnet.port;
            if answers(&computer.dns, ip, port).await {
                computer.url = Some(format!("https://{}:{port}", computer.dns));
            }
            computer
        });
    }
    let mut computers = jobs.join_all().await;
    computers.sort_by(|a, b| a.dns.cmp(&b.dns));
    Ok(Status::Hosts(
        Account {
            login: node.owner,
            dns: node.dns_name,
        },
        computers,
    ))
}

async fn remote_report(base: &str) -> Result<String> {
    let text = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()?
        .get(format!("{base}/v1/debug"))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    if !text.starts_with("# nanoctl debug report") {
        bail!("not a report");
    }
    Ok(text)
}

async fn answers(dns: &str, ip: std::net::IpAddr, port: u16) -> bool {
    let check = async {
        let info: serde_json::Value = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(3))
            .resolve(dns, std::net::SocketAddr::new(ip, port))
            .build()?
            .get(format!("https://{dns}:{port}/v1/info"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        anyhow::Ok(info["capabilities"].is_object() && info["hostName"].is_string())
    };
    check.await.unwrap_or(false)
}
