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

// Verify the nanoctl endpoint on the user's own online devices. Never pass
// arbitrary peer-provided URLs to the browser or forward credentials.
async fn find(config: &AgentConfig) -> Result<crate::setup_protocol::Status> {
    use crate::{
        setup_protocol::{Status, TEST_PORT},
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
        .filter(|p| p.online && p.tags.is_empty())
        .take(32)
    {
        if crate::tls::validate_dns_name(&peer.dns_name).is_err() {
            continue;
        }
        let Some(ip) = peer.ips.into_iter().find(|ip| ip.is_ipv4()) else {
            continue;
        };
        jobs.spawn(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(3))
                .resolve(&peer.dns_name, std::net::SocketAddr::new(ip, TEST_PORT))
                .build()
                .ok()?;
            for port in [TEST_PORT, 7337] {
                let base = format!("https://{}:{port}", peer.dns_name);
                let Ok(response) = client.get(format!("{base}/v1/info")).send().await else {
                    continue;
                };
                if !response.status().is_success() {
                    continue;
                }
                let info = response.json::<serde_json::Value>().await.ok()?;
                if info["capabilities"].is_object() && info["hostName"].is_string() {
                    return Some(base);
                }
            }
            None
        });
    }
    let mut urls = vec![];
    while let Some(result) = jobs.join_next().await {
        if let Ok(Some(url)) = result {
            urls.push(url);
        }
    }
    urls.sort();
    Ok(Status::Hosts(
        Account {
            login: node.owner,
            dns: node.dns_name,
        },
        urls,
    ))
}
