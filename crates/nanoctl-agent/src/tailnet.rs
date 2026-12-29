use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::TailnetConfig;

pub const CAPABILITY: &str = "extoci.lol/cap/nanoctl";
const WHOIS_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub ips: Vec<IpAddr>,
    pub dns_name: String,
    pub host_name: String,
    pub owner: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Peer {
    pub host_name: String,
    pub dns_name: String,
    pub ips: Vec<IpAddr>,
    pub os: String,
    pub online: bool,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub login: String,
    pub display_name: String,
    pub tags: Vec<String>,
    #[serde(skip)]
    pub grants: Option<Vec<Value>>,
    #[serde(skip)]
    pub device_name: String,
    #[serde(skip)]
    #[cfg_attr(not(all(windows, feature = "media")), allow(dead_code))]
    pub device_os: String,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How Tailscale carries traffic to one device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// Both devices are on the same private network.
    Local,
    Direct,
    /// The relay's name, or empty when another device relays.
    Relay(String),
}

impl Route {
    /// The answer to a viewer's `route` request.
    pub fn message(&self) -> Value {
        match self {
            Self::Local => serde_json::json!({"type": "route", "route": "local"}),
            Self::Direct => serde_json::json!({"type": "route", "route": "direct"}),
            Self::Relay(name) => {
                serde_json::json!({"type": "route", "route": "relay", "relay": name})
            }
        }
    }
}

pub trait Tailnet: Send + Sync {
    fn peers(&self) -> BoxFuture<'_, Result<Vec<Peer>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// How traffic reaches each active device: directly or through a relay.
    /// A relay adds delay and often limits speed.
    fn paths(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// How traffic reaches one device. None when unknown.
    fn route(&self, _ip: IpAddr) -> BoxFuture<'_, Option<Route>> {
        Box::pin(async { None })
    }
    fn status(&self) -> BoxFuture<'_, Result<Node>>;
    fn whois(&self, peer: SocketAddr) -> BoxFuture<'_, Result<Identity>>;
    fn invalidate_whois(&self, _ip: IpAddr) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn invalidate_cache(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn cert<'a>(
        &'a self,
        _: &'a str,
        _: &'a std::path::Path,
        _: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { bail!("certificate issuance is unavailable") })
    }
}

#[derive(Default)]
struct WhoisCache {
    generation: u64,
    entries: HashMap<IpAddr, (Instant, Identity)>,
}

pub struct CliTailnet {
    path: PathBuf,
    cache: Mutex<WhoisCache>,
    whois_flights: Mutex<HashMap<IpAddr, Arc<Mutex<()>>>>,
}

impl CliTailnet {
    pub fn discover(config: &TailnetConfig) -> Result<Self> {
        let configured = config.tailscale_cli.as_ref().filter(|path| {
            let allowed = crate::windows_install::may_start_program(path);
            if !allowed {
                tracing::warn!(
                    path = %path.display(),
                    "Ignoring tailscale_cli. nanoctl runs as administrator and only starts programs from Program Files"
                );
            }
            allowed
        });
        let path = if let Some(path) = configured {
            path.clone()
        } else {
            let mut paths = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|path| {
                    path.join(if cfg!(windows) {
                        "tailscale.exe"
                    } else {
                        "tailscale"
                    })
                })
                .collect::<Vec<_>>();
            paths.push(PathBuf::from(
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            ));
            if let Some(program_files) = std::env::var_os("ProgramFiles") {
                paths.push(
                    PathBuf::from(program_files)
                        .join("Tailscale")
                        .join("tailscale.exe"),
                );
            }
            paths
                .into_iter()
                .find(|path| path.is_file() && crate::windows_install::may_start_program(path))
                .context(
                    "tailscale CLI not found; install Tailscale or set tailnet.tailscale_cli",
                )?
        };
        Ok(Self {
            path,
            cache: Mutex::new(WhoisCache::default()),
            whois_flights: Mutex::new(HashMap::new()),
        })
    }

    async fn cached_whois(
        &self,
        peer: SocketAddr,
        lookup: impl Future<Output = Result<Identity>>,
    ) -> Result<Identity> {
        // Tailscale identity belongs to the node address, not the ephemeral
        // source port. Keying the cache by SocketAddr made every reconnect a
        // cache miss and put a tailscale CLI subprocess back in the connect path.
        let key = peer.ip();
        if let Some((time, identity)) = self.cache.lock().await.entries.get(&key)
            && time.elapsed() < WHOIS_CACHE_TTL
        {
            return Ok(identity.clone());
        }
        let flight = {
            let mut flights = self.whois_flights.lock().await;
            if flights.len() >= 1024 {
                flights.clear();
            }
            flights.entry(key).or_default().clone()
        };
        // /v1/info and /v1/connect can authenticate in parallel. Single-flight
        // the subprocess per node so only the loser of that race waits; it then
        // uses the winner's cached identity instead of spawning whois again.
        let _flight = flight.lock().await;
        let generation = {
            let cache = self.cache.lock().await;
            if let Some((time, identity)) = cache.entries.get(&key)
                && time.elapsed() < WHOIS_CACHE_TTL
            {
                return Ok(identity.clone());
            }
            cache.generation
        };
        let result = lookup.await;
        let identity = match result {
            Ok(identity) => identity,
            Err(error) => {
                let mut cache = self.cache.lock().await;
                if cache.generation == generation {
                    cache.entries.remove(&key);
                }
                return Err(error);
            }
        };
        let mut cache = self.cache.lock().await;
        if cache.generation == generation {
            cache
                .entries
                .retain(|_, (time, _)| time.elapsed() < WHOIS_CACHE_TTL);
            if cache.entries.len() >= 1024 {
                cache.generation += 1;
                cache.entries.clear();
            }
            cache
                .entries
                .insert(key, (Instant::now(), identity.clone()));
        }
        Ok(identity)
    }

    fn process(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.path);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        cmd.kill_on_drop(true);
        cmd
    }

    pub(crate) async fn local_status(&self) -> Result<Value> {
        self.command(&["status", "--json", "--peers=false"]).await
    }

    pub(crate) async fn command(&self, args: &[&str]) -> Result<Value> {
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            self.process().args(args).kill_on_drop(true).output(),
        )
        .await
        .context("tailscale CLI timed out")??;
        if !output.status.success() {
            bail!("tailscale CLI failed; is tailscaled running and logged in?");
        }
        serde_json::from_slice(&output.stdout).context("invalid tailscale JSON")
    }
}

impl Tailnet for CliTailnet {
    fn peers(&self) -> BoxFuture<'_, Result<Vec<Peer>>> {
        Box::pin(async move { parse_peers(self.command(&["status", "--json"]).await?) })
    }
    fn paths(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async move { Ok(parse_paths(&self.command(&["status", "--json"]).await?)) })
    }
    fn route(&self, ip: IpAddr) -> BoxFuture<'_, Option<Route>> {
        Box::pin(async move { parse_route(&self.command(&["status", "--json"]).await.ok()?, ip) })
    }
    fn cert<'a>(
        &'a self,
        dns: &'a str,
        cert: &'a std::path::Path,
        key: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            crate::tls::validate_dns_name(dns)?;
            let output = tokio::time::timeout(
                Duration::from_secs(60),
                self.process()
                    .arg("cert")
                    .arg("--cert-file")
                    .arg(cert)
                    .arg("--key-file")
                    .arg(key)
                    .arg(dns)
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .context("tailscale cert timed out")??;
            if !output.status.success() {
                bail!("tailscale cert failed; {}", crate::tls::CERT_HINT);
            }
            Ok(())
        })
    }
    fn status(&self) -> BoxFuture<'_, Result<Node>> {
        Box::pin(async move { parse_status(self.command(&["status", "--json"]).await?) })
    }

    fn whois(&self, peer: SocketAddr) -> BoxFuture<'_, Result<Identity>> {
        Box::pin(async move {
            self.cached_whois(peer, async {
                parse_whois(
                    self.command(&["whois", "--json", &peer.to_string()])
                        .await?,
                )
            })
            .await
        })
    }

    fn invalidate_whois(&self, ip: IpAddr) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut cache = self.cache.lock().await;
            cache.generation += 1;
            cache.entries.remove(&ip);
        })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut cache = self.cache.lock().await;
            cache.generation += 1;
            cache.entries.clear();
        })
    }
}

pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => u32::from(ip) & 0xffc00000 == 0x64400000,
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    backend_state: String,
    #[serde(rename = "Self")]
    node: StatusNode,
    #[serde(default)]
    user: HashMap<String, Profile>,
}

#[derive(Deserialize)]
struct StatusNode {
    #[serde(rename = "TailscaleIPs", default)]
    ips: Vec<IpAddr>,
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "HostName", default)]
    host_name: String,
    #[serde(rename = "UserID", default)]
    user_id: u64,
    #[serde(rename = "Tags", default, deserialize_with = "null_default")]
    tags: Vec<String>,
}

fn null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
struct Profile {
    #[serde(default)]
    login_name: String,
    #[serde(default)]
    display_name: String,
}

pub fn parse_status(value: Value) -> Result<Node> {
    let status: Status = serde_json::from_value(value)?;
    if status.backend_state != "Running" {
        bail!("tailscale is not running");
    }
    let ips = status
        .node
        .ips
        .into_iter()
        .filter(|ip| is_tailnet_ip(*ip))
        .collect::<Vec<_>>();
    if ips.is_empty() {
        bail!("tailscale has no tailnet addresses");
    }
    let owner = if status.node.tags.is_empty() {
        status
            .user
            .get(&status.node.user_id.to_string())
            .map(|user| user.login_name.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok(Node {
        ips,
        dns_name: status.node.dns_name.trim_end_matches('.').to_owned(),
        host_name: status.node.host_name,
        owner,
    })
}

fn parse_route(status: &Value, ip: IpAddr) -> Option<Route> {
    let ip = ip.to_string();
    let peer = status["Peer"].as_object()?.values().find(|peer| {
        peer["TailscaleIPs"]
            .as_array()
            .is_some_and(|ips| ips.iter().any(|value| *value == ip))
    })?;
    let text = |key: &str| peer[key].as_str().unwrap_or_default();
    if text("CurAddr").is_empty() {
        let name = if text("PeerRelay").is_empty() {
            text("Relay")
        } else {
            ""
        };
        return Some(Route::Relay(name.to_owned()));
    }
    let local = text("CurAddr")
        .parse::<SocketAddr>()
        .is_ok_and(|address| match address.ip() {
            IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
            IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
        });
    Some(if local { Route::Local } else { Route::Direct })
}

fn parse_paths(status: &Value) -> Vec<String> {
    let mut paths: Vec<String> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .filter(|peer| peer["Active"] == true)
        .map(|peer| {
            let text = |key: &str| peer[key].as_str().unwrap_or_default();
            let path = if !text("CurAddr").is_empty() {
                "direct".to_owned()
            } else if !text("PeerRelay").is_empty() {
                "relayed by another device".to_owned()
            } else if !text("Relay").is_empty() {
                format!("relayed through {}", text("Relay"))
            } else {
                "unknown".to_owned()
            };
            format!("{} ({}): {path}", text("HostName"), text("OS"))
        })
        .collect();
    paths.sort_unstable();
    paths
}

pub fn parse_peers(value: Value) -> Result<Vec<Peer>> {
    #[derive(Deserialize)]
    struct RawPeer {
        #[serde(flatten)]
        node: StatusNode,
        #[serde(rename = "OS", default)]
        os: String,
        #[serde(rename = "Online", default)]
        online: bool,
    }
    let peers: HashMap<String, RawPeer> = serde_json::from_value(
        value
            .get("Peer")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    )?;
    Ok(peers
        .into_values()
        .filter_map(|peer| {
            let ips: Vec<_> = peer
                .node
                .ips
                .into_iter()
                .filter(|ip| is_tailnet_ip(*ip))
                .collect();
            (!ips.is_empty()).then(|| Peer {
                host_name: peer.node.host_name,
                dns_name: peer.node.dns_name.trim_end_matches('.').to_owned(),
                ips,
                os: peer.os,
                online: peer.online,
                tags: peer.node.tags,
            })
        })
        .collect())
}

pub fn parse_whois(value: Value) -> Result<Identity> {
    let profile: Profile = serde_json::from_value(
        value
            .get("UserProfile")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({})),
    )?;
    let tags: Vec<String> = serde_json::from_value(
        value
            .pointer("/Node/Tags")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
    )?;
    let grants = value
        .get("CapMap")
        .and_then(|caps| caps.get(CAPABILITY))
        .map(|grants| serde_json::from_value(grants.clone()))
        .transpose()?;
    if profile.login_name.is_empty() && tags.is_empty() {
        bail!("peer has no tailnet identity");
    }
    Ok(Identity {
        device_name: value
            .pointer("/Node/Name")
            .and_then(Value::as_str)
            .and_then(|name| name.split('.').next())
            .unwrap_or_default()
            .into(),
        device_os: value
            .pointer("/Node/Hostinfo/OS")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        login: profile.login_name,
        display_name: profile.display_name,
        tags,
        grants,
    })
}

pub fn authorize(config: &TailnetConfig, node: &Node, peer: &Identity) -> Option<bool> {
    if !peer.tags.is_empty() && !peer.tags.iter().any(|tag| config.allow_tags.contains(tag)) {
        return None;
    }
    if let Some(grants) = &peer.grants {
        return Some(
            grants
                .iter()
                .any(|grant| grant.get("control") == Some(&Value::Bool(true))),
        );
    }
    if !peer.tags.is_empty() {
        return Some(true);
    }
    if !peer.login.is_empty()
        && (config.allow_users.contains(&peer.login)
            || (config.allow_users.is_empty() && peer.login == node.owner))
    {
        return Some(true);
    }
    None
}

struct LazyTailnet {
    config: TailnetConfig,
    cli: Mutex<Option<Arc<CliTailnet>>>,
}

impl LazyTailnet {
    async fn cli(&self) -> Result<Arc<CliTailnet>> {
        let mut cli = self.cli.lock().await;
        if cli.is_none() {
            *cli = Some(Arc::new(CliTailnet::discover(&self.config)?));
        }
        Ok(cli.as_ref().unwrap().clone())
    }
}

impl Tailnet for LazyTailnet {
    fn peers(&self) -> BoxFuture<'_, Result<Vec<Peer>>> {
        Box::pin(async move { self.cli().await?.peers().await })
    }
    fn paths(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async move { self.cli().await?.paths().await })
    }
    fn route(&self, ip: IpAddr) -> BoxFuture<'_, Option<Route>> {
        Box::pin(async move { self.cli().await.ok()?.route(ip).await })
    }
    fn cert<'a>(
        &'a self,
        dns: &'a str,
        cert: &'a std::path::Path,
        key: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { self.cli().await?.cert(dns, cert, key).await })
    }
    fn status(&self) -> BoxFuture<'_, Result<Node>> {
        Box::pin(async move { self.cli().await?.status().await })
    }
    fn whois(&self, peer: SocketAddr) -> BoxFuture<'_, Result<Identity>> {
        Box::pin(async move { self.cli().await?.whois(peer).await })
    }
    fn invalidate_whois(&self, ip: IpAddr) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let cli = self.cli.lock().await.clone();
            if let Some(cli) = cli {
                cli.invalidate_whois(ip).await;
            }
        })
    }
    fn invalidate_cache(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let cli = self.cli.lock().await.clone();
            if let Some(cli) = cli {
                cli.invalidate_cache().await;
            }
        })
    }
}

pub fn real(config: &TailnetConfig) -> Arc<dyn Tailnet> {
    Arc::new(LazyTailnet {
        config: config.clone(),
        cli: Mutex::new(None),
    })
}

pub fn urls(node: &Node, port: u16) -> Vec<String> {
    let mut urls = node
        .ips
        .iter()
        .map(|ip| format!("http://{}/", SocketAddr::new(*ip, port)))
        .collect::<Vec<_>>();
    if !node.dns_name.is_empty() {
        urls.insert(0, format!("http://{}:{port}/", node.dns_name));
    }
    urls
}

#[cfg(test)]
pub struct FakeTailnet {
    pub node: Node,
    pub identity: Identity,
}

#[cfg(test)]
impl Tailnet for FakeTailnet {
    fn route(&self, _: IpAddr) -> BoxFuture<'_, Option<Route>> {
        Box::pin(async { Some(Route::Local) })
    }
    fn status(&self) -> BoxFuture<'_, Result<Node>> {
        Box::pin(async move { Ok(self.node.clone()) })
    }
    fn whois(&self, _: SocketAddr) -> BoxFuture<'_, Result<Identity>> {
        Box::pin(async move { Ok(self.identity.clone()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn route_comes_from_the_matching_device() {
        let status = json!({"Peer": {
            "a": {"TailscaleIPs": ["100.64.0.2", "fd7a:115c:a1e0::2"], "CurAddr": "", "Relay": "fra"},
            "b": {"TailscaleIPs": ["100.64.0.3"], "CurAddr": "192.0.2.1:41641", "Relay": "fra"},
            "c": {"TailscaleIPs": ["100.64.0.4"], "CurAddr": "192.168.1.20:41641", "Relay": "fra"},
            "d": {"TailscaleIPs": ["100.64.0.5"], "CurAddr": "[fe80::1]:41641"},
            "e": {"TailscaleIPs": ["100.64.0.6"], "PeerRelay": "192.0.2.9:7777", "Relay": "fra"},
        }});
        let route = |ip: &str| parse_route(&status, ip.parse().unwrap());
        let fra = Some(Route::Relay("fra".into()));
        assert_eq!(route("100.64.0.2"), fra);
        assert_eq!(route("fd7a:115c:a1e0::2"), fra);
        assert_eq!(route("100.64.0.3"), Some(Route::Direct));
        assert_eq!(route("100.64.0.4"), Some(Route::Local));
        assert_eq!(route("100.64.0.5"), Some(Route::Local));
        assert_eq!(route("100.64.0.6"), Some(Route::Relay(String::new())));
        assert_eq!(route("100.64.0.7"), None);
        assert_eq!(parse_route(&json!({}), "100.64.0.2".parse().unwrap()), None);
    }

    #[tokio::test]
    async fn whois_started_before_invalidation_cannot_repopulate_cache() {
        for invalidate_all in [false, true] {
            let tailnet = CliTailnet {
                path: PathBuf::from("unused-tailscale"),
                cache: Mutex::new(WhoisCache::default()),
                whois_flights: Mutex::new(HashMap::new()),
            };
            let peer: SocketAddr = "100.64.1.2:40000".parse().unwrap();
            let started = tokio::sync::Notify::new();
            let release = tokio::sync::Notify::new();
            let lookup = tailnet.cached_whois(peer, async {
                started.notify_one();
                release.notified().await;
                Ok(Identity {
                    login: "old@example.com".into(),
                    ..Default::default()
                })
            });
            let invalidate = async {
                started.notified().await;
                if invalidate_all {
                    tailnet.invalidate_cache().await;
                } else {
                    tailnet.invalidate_whois(peer.ip()).await;
                }
                release.notify_one();
            };
            let (result, ()) = tokio::join!(lookup, invalidate);
            assert_eq!(result.unwrap().login, "old@example.com");
            assert!(tailnet.cache.lock().await.entries.is_empty());

            let fresh = tailnet
                .cached_whois(peer, async {
                    Ok(Identity {
                        login: "new@example.com".into(),
                        ..Default::default()
                    })
                })
                .await
                .unwrap();
            assert_eq!(fresh.login, "new@example.com");
            assert_eq!(
                tailnet.cache.lock().await.entries[&peer.ip()].1.login,
                "new@example.com"
            );
        }
    }

    #[test]
    fn peer_samples() {
        assert!(parse_peers(json!({"Peer":null})).unwrap().is_empty());
        let peers = parse_peers(json!({"Peer": {
            "key:one":{"HostName":"desktop","DNSName":"desktop.tail.ts.net.","TailscaleIPs":["100.64.1.2","192.168.1.2"],"OS":"linux","Online":false,"Tags":["tag:desktop"]},
            "key:two":{"HostName":"invalid","TailscaleIPs":["192.168.1.3"],"Tags":null}
        }})).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].dns_name, "desktop.tail.ts.net");
        assert_eq!(peers[0].ips.len(), 1);
        assert!(!peers[0].online);
        assert_eq!(peers[0].tags, ["tag:desktop"]);
        assert!(parse_peers(json!({"Peer": []})).is_err());
    }

    #[test]
    fn status_and_whois_samples() {
        let node = parse_status(json!({"BackendState":"Running","Self":{"TailscaleIPs":["100.100.1.2","fd7a:115c:a1e0::1234"],"DNSName":"host.tail123.ts.net.","HostName":"host","UserID":123},"User":{"123":{"LoginName":"owner@example.com","DisplayName":"Owner"}}})).unwrap();
        assert_eq!(node.owner, "owner@example.com");
        assert_eq!(node.dns_name, "host.tail123.ts.net");
        assert_eq!(node.ips.len(), 2);
        let peer = parse_whois(json!({"Node":{"Tags": ["tag:ops"]},"UserProfile":{"LoginName":"tagged-devices","DisplayName":"Tagged Devices"},"CapMap":{CAPABILITY:[{"control":false}]}})).unwrap();
        assert_eq!(peer.tags, ["tag:ops"]);
        assert!(peer.grants.is_some());
        assert!(parse_whois(json!({})).is_err());
        assert!(parse_status(json!({"BackendState":"Stopped"})).is_err());
    }

    #[tokio::test]
    async fn whois_cache_reuses_node_identity_across_ephemeral_ports() {
        let tailnet = CliTailnet {
            path: PathBuf::from(if cfg!(windows) {
                "missing-tailscale.exe"
            } else {
                "/missing/tailscale"
            }),
            cache: Mutex::new(WhoisCache::default()),
            whois_flights: Mutex::new(HashMap::new()),
        };
        let ip: IpAddr = "100.64.1.2".parse().unwrap();
        let identity = Identity {
            login: "owner@example.com".into(),
            ..Default::default()
        };
        tailnet
            .cache
            .lock()
            .await
            .entries
            .insert(ip, (Instant::now(), identity));
        for port in [40_000, 40_001] {
            let cached = tailnet.whois(SocketAddr::new(ip, port)).await.unwrap();
            assert_eq!(cached.login, "owner@example.com");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_whois_for_one_node_single_flights_tailscale_cli() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let directory = std::env::temp_dir().join(format!(
            "nanoctl-whois-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&directory).unwrap();
        let script = directory.join("tailscale");
        let count = directory.join("count");
        let quote = |path: &std::path::Path| {
            format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
        };
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho x >> {}\nsleep 0.05\nprintf '%s\\n' '{{\"UserProfile\":{{\"LoginName\":\"owner@example.com\",\"DisplayName\":\"Owner\"}},\"Node\":{{\"Tags\":[]}}}}'\n",
                quote(&count)
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let tailnet = CliTailnet {
            path: script,
            cache: Mutex::new(WhoisCache::default()),
            whois_flights: Mutex::new(HashMap::new()),
        };
        let ip: IpAddr = "100.64.1.2".parse().unwrap();
        let one = tailnet.whois(SocketAddr::new(ip, 40_000));
        let two = tailnet.whois(SocketAddr::new(ip, 40_001));
        let (one, two) = tokio::join!(one, two);
        assert_eq!(one.unwrap().login, "owner@example.com");
        assert_eq!(two.unwrap().login, "owner@example.com");
        assert_eq!(fs::read_to_string(&count).unwrap().lines().count(), 1);
        let _ = fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn invalidate_whois_and_cache_evict_stale_entries() {
        let tailnet = CliTailnet {
            path: PathBuf::from(if cfg!(windows) {
                "missing-tailscale.exe"
            } else {
                "/missing/tailscale"
            }),
            cache: Mutex::new(WhoisCache::default()),
            whois_flights: Mutex::new(HashMap::new()),
        };
        let ip1: IpAddr = "100.64.1.2".parse().unwrap();
        let ip2: IpAddr = "100.64.1.3".parse().unwrap();
        let identity = Identity {
            login: "owner@example.com".into(),
            ..Default::default()
        };
        {
            let mut cache = tailnet.cache.lock().await;
            cache
                .entries
                .insert(ip1, (Instant::now(), identity.clone()));
            cache.entries.insert(ip2, (Instant::now(), identity));
        }

        tailnet.invalidate_whois(ip1).await;
        assert!(tailnet.whois(SocketAddr::new(ip1, 40_000)).await.is_err());
        assert_eq!(
            tailnet
                .whois(SocketAddr::new(ip2, 40_000))
                .await
                .unwrap()
                .login,
            "owner@example.com"
        );

        tailnet.invalidate_cache().await;
        assert!(tailnet.whois(SocketAddr::new(ip2, 40_000)).await.is_err());
    }

    #[tokio::test]
    async fn expired_whois_failure_removes_entry_from_cache() {
        let tailnet = CliTailnet {
            path: PathBuf::from(if cfg!(windows) {
                "missing-tailscale.exe"
            } else {
                "/missing/tailscale"
            }),
            cache: Mutex::new(WhoisCache::default()),
            whois_flights: Mutex::new(HashMap::new()),
        };
        let ip: IpAddr = "100.64.1.9".parse().unwrap();
        tailnet.cache.lock().await.entries.insert(
            ip,
            (
                Instant::now() - WHOIS_CACHE_TTL - Duration::from_secs(1),
                Identity {
                    login: "stale@example.com".into(),
                    ..Default::default()
                },
            ),
        );
        assert!(tailnet.whois(SocketAddr::new(ip, 50_000)).await.is_err());
        assert!(!tailnet.cache.lock().await.entries.contains_key(&ip));
    }

    #[test]
    fn policy() {
        let mut config = TailnetConfig::default();
        let node = Node {
            owner: "owner@example.com".into(),
            ..Default::default()
        };
        let mut peer = Identity {
            login: node.owner.clone(),
            ..Default::default()
        };
        assert_eq!(authorize(&config, &node, &peer), Some(true));
        peer.login = "other@example.com".into();
        assert_eq!(authorize(&config, &node, &peer), None);
        config.allow_users.push(peer.login.clone());
        assert_eq!(authorize(&config, &node, &peer), Some(true));
        peer.grants = Some(vec![json!({})]);
        assert_eq!(authorize(&config, &node, &peer), Some(false));
        peer.grants = Some(vec![json!({"control":false})]);
        assert_eq!(authorize(&config, &node, &peer), Some(false));
        peer.grants = Some(vec![json!({"control":true})]);
        assert_eq!(authorize(&config, &node, &peer), Some(true));
        peer.tags.push("tag:ops".into());
        assert_eq!(authorize(&config, &node, &peer), None);
        config.allow_tags.push("tag:ops".into());
        assert_eq!(authorize(&config, &node, &peer), Some(true));
        peer.grants = None;
        assert_eq!(authorize(&config, &node, &peer), Some(true));
    }
}
