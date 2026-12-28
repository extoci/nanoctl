//! The development host has no installer, updater or published service commands.
use crate::{
    config::AgentConfig,
    service_control::{ServiceControl, StartOutcome},
    setup_protocol::Account,
};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

pub fn root() -> PathBuf {
    let path = PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA required"));
    assert!(path.is_absolute());
    path.join("nanoctl-prealpha")
}

pub fn confirmed() -> Result<Account> {
    Ok(serde_json::from_slice(&std::fs::read(
        root().join("account.json"),
    )?)?)
}

pub async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let mut config = AgentConfig::default();
    config.tailnet.port = crate::setup_protocol::TEST_PORT;
    match args.first().map(String::as_str) {
        Some("find") => {
            println!("{}", serde_json::to_string(&find(&config).await?)?);
        }
        Some("setup-status") => {
            let status = match args.get(1).map(String::as_str) {
                Some("--check-certificate") => {
                    let expected: Account = serde_json::from_reader(std::io::stdin().lock())?;
                    crate::setup::check_account(&config.tailnet, |current| {
                        current == &expected
                            && (confirmed().as_ref().ok() == Some(current)
                                || crate::tls::previously_certified(&current.dns))
                    })
                    .await
                }
                Some("--certificate") => {
                    let consent = serde_json::from_reader(std::io::stdin().lock())?;
                    crate::setup::check(&config.tailnet, Some(consent)).await
                }
                None => crate::setup::check(&config.tailnet, None).await,
                _ => bail!("unknown setup action"),
            };
            println!("{}", serde_json::to_string(&status)?);
        }
        Some("labs") => {
            if args.get(1).map(String::as_str) == Some("--choose") {
                let ids: Vec<String> = serde_json::from_reader(std::io::stdin().lock())?;
                crate::labs::choose(&ids)?;
            }
            println!("{}", serde_json::to_string(&crate::labs::list()?)?);
        }
        // What `nanoctl debug` prints, for this computer or one it can control.
        Some("report") => match args.get(1) {
            Some(base) => print!("{}", remote_report(base).await?),
            None => print!(
                "{}",
                crate::diagnostics::report(
                    &config,
                    None,
                    crate::diagnostics::REPORT_LOG_LINES
                )
                .await
            ),
        },
        // `--dangerously-log-everything` until the app closes this end of the pipe.
        Some("record") => {
            let switch = crate::recording::Switch::hold()?;
            tokio::task::spawn_blocking(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()))
                .await??;
            println!("{}", switch.collect().await?.display());
        }
        Some("send-recording") => {
            let [_, base, id, file] = args.as_slice() else {
                bail!("missing recording");
            };
            let file = PathBuf::from(file);
            let sent = crate::recording::send(base, id.parse()?, &file).await;
            let _ = std::fs::remove_file(file);
            sent?;
        }
        Some("stop") => {
            crate::service_control::request_stop().await?;
        }
        #[cfg(windows)]
        Some("driver") => {
            vigem_client::Client::connect().context("ViGEmBus unavailable")?;
        }
        Some("run") => {
            confirmed()?;
            crate::init_logging(
                None,
                &crate::Command::Run {
                    verbose: false,
                    dangerously_log_everything: false,
                },
            )?;
            let StartOutcome::Acquired(control) = ServiceControl::acquire()? else {
                bail!("host busy")
            };
            crate::labs::init()?;
            #[cfg(windows)]
            let _tray = crate::tray::start();
            let ready = root().join("listening");
            let _ = std::fs::remove_file(&ready);
            let result = crate::service::run_prealpha(config, control).await;
            let _ = std::fs::remove_file(ready);
            result?;
        }
        _ => bail!("Launch nanoctl-prealpha.exe"),
    }
    Ok(())
}

// Look for nanoctl on the user's own devices. Never follow addresses a peer
// provides or forward credentials.
async fn find(config: &AgentConfig) -> Result<crate::setup_protocol::Status> {
    use crate::{
        setup_protocol::{Computer, Status, TEST_PORT},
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
            // Ask both ports at once so a computer without the pre-alpha is not slow to appear.
            let (test, published) = tokio::join!(
                answers(&computer.dns, ip, TEST_PORT),
                answers(&computer.dns, ip, 7337)
            );
            computer.url = [(test, TEST_PORT), (published, 7337)]
                .into_iter()
                .find(|(found, _)| *found)
                .map(|(_, port)| format!("https://{}:{port}", computer.dns));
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
