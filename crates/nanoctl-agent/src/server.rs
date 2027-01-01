use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, bail};
use axum::{
    Extension, Router,
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc, oneshot, watch};

use crate::{
    config::AgentConfig,
    tailnet::{self, Identity, Node, Tailnet},
};

fn udp_start_viewer_limits(message: &Value) -> crate::adaptive::ViewerLimits {
    crate::adaptive::ViewerLimits {
        max_fps: message
            .get("maxFps")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok()),
        max_bitrate_kbps: message
            .get("maxBitrateKbps")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok()),
        ..Default::default()
    }
}

fn udp_query_viewer_limits(query: Option<&str>) -> crate::adaptive::ViewerLimits {
    let mut message = json!({});
    for (key, value) in query
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
    {
        if matches!(key, "maxFps" | "maxBitrateKbps") {
            message[key] = value.parse::<u64>().ok().map_or(Value::Null, Value::from);
        }
    }
    udp_start_viewer_limits(&message)
}

fn parse_resume_token(query: Option<&str>) -> Option<String> {
    query?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(k, v)| (k == "resume" && !v.is_empty()).then(|| v.to_owned()))
}

#[derive(Debug)]
#[cfg_attr(not(feature = "udp"), allow(dead_code))]
struct UdpOffer {
    #[cfg_attr(not(all(windows, feature = "media")), allow(dead_code))]
    cursor: bool,
    #[cfg_attr(not(feature = "svt-av1"), allow(dead_code))]
    software_av1: bool,
    /// The viewer can show 4:4:4 HEVC.
    #[cfg_attr(not(all(windows, feature = "media")), allow(dead_code))]
    full_color: bool,
    codecs: Vec<String>,
    audio: bool,
}

fn query_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |byte: u8| -> Option<u8> {
                match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_udp_offer(query: Option<&str>) -> Option<UdpOffer> {
    let mut enabled = false;
    let mut cursor = false;
    let mut software_av1 = false;
    let mut full_color = false;
    let mut codecs = Vec::new();
    let mut audio = true;
    for (key, value) in query?.split('&').filter_map(|pair| pair.split_once('=')) {
        match key {
            "cursor" => cursor = value == "1",
            "softwareAv1" => software_av1 = value == "1",
            "fullColor" => full_color = value == "1",
            "udp" => enabled = matches!(value, "1" | "true"),
            "codecs" => {
                codecs = query_decode(value)
                    .split(',')
                    .filter(|codec| !codec.is_empty() && codec.len() <= 32)
                    .take(8)
                    .map(str::to_owned)
                    .collect();
            }
            "audio" => audio = !matches!(value, "0" | "false"),
            _ => {}
        }
    }
    (enabled && !codecs.is_empty()).then_some(UdpOffer {
        cursor,
        codecs,
        audio,
        software_av1,
        full_color,
    })
}

#[cfg(feature = "udp")]
async fn select_udp_bind_ip(state: &Arc<ServerState>) -> Result<std::net::IpAddr> {
    let node = state.node.read().await;
    let loopback = dev_user().is_some()
        || (cfg!(test)
            && state.config.tailnet.serve_loopback
            && node.ips.iter().all(|ip| ip.is_loopback()));
    crate::udp_transport::select_bind_ip(&node.ips, loopback)
}

#[cfg(all(windows, feature = "media", feature = "udp"))]
fn av2_requested(control: bool, codecs: &[String]) -> bool {
    control
        && codecs.first().is_some_and(|id| id == "av2")
        && crate::media::av2_encoder::available()
}

#[cfg(feature = "udp")]
#[allow(clippy::too_many_arguments)]
async fn start_udp_session(
    state: &Arc<ServerState>,
    control: bool,
    codecs: &[String],
    software_av1: bool,
    wants_audio: bool,
    host_system_audio: bool,
    outgoing: mpsc::Sender<Value>,
    audio_output: &watch::Sender<Option<String>>,
) -> Result<crate::udp_transport::UdpHostSession> {
    let bind_ip = select_udp_bind_ip(state).await?;
    #[cfg(feature = "media")]
    crate::media::ensure_codecs_probed_async(state.config.quality.encoder).await;
    #[cfg(all(windows, feature = "media"))]
    let experimental = av2_requested(control, codecs).then_some(crate::codec::VideoCodec::Av2);
    #[cfg(not(all(windows, feature = "media")))]
    let experimental: Option<crate::codec::VideoCodec> = None;
    let codec = if let Some(selected) = experimental {
        selected
    } else if software_av1 && codecs.iter().any(|id| id.eq_ignore_ascii_case("av1")) {
        crate::codec::VideoCodec::Av1
    } else {
        crate::udp_transport::negotiate_codec(codecs)?
    };
    let allow_software_av1 = software_av1
        || matches!(
            state.config.quality.codec,
            crate::config::CodecPreference::Av1
        );
    let session = crate::udp_transport::UdpHostSession::start_selected(
        bind_ip,
        codec,
        allow_software_av1,
        wants_audio,
        state.config.features.remote_input && control,
        state.config.features.clipboard && state.config.features.remote_input && control,
        (state.config.features.system_audio && host_system_audio).then(|| audio_output.subscribe()),
        outgoing,
    )
    .await?;
    #[cfg(test)]
    state
        .udp_starts
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    {
        *state.udp_observation.lock().unwrap() = Some(UdpStartupObservation {
            #[cfg(feature = "media")]
            keyframes: session.keyframe_requests(),
            limits: session.viewer_limits(),
        });
    }
    Ok(session)
}

#[cfg(all(test, feature = "udp"))]
struct UdpStartupObservation {
    #[cfg(feature = "media")]
    keyframes: watch::Receiver<u64>,
    limits: watch::Receiver<crate::adaptive::ViewerLimits>,
}

#[cfg(feature = "media")]
fn spawn_session_media(
    session: &crate::udp_transport::UdpHostSession,
    state: &ServerState,
) -> crate::media::VideoPipeline {
    #[cfg(test)]
    state
        .media_starts
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    state
        .media_start_limits
        .lock()
        .unwrap()
        .push(*session.viewer_limits().borrow());
    crate::service::spawn_media_udp(session, &state.config)
}

struct ResumeRequest {
    #[cfg_attr(not(feature = "udp"), allow(dead_code))]
    token: String,
    socket: WebSocket,
    reply: oneshot::Sender<std::result::Result<(), WebSocket>>,
}

struct ActiveSession {
    stop: watch::Sender<String>,
    task: tokio::task::JoinHandle<()>,
    identity_login: String,
    identity_tags: Vec<String>,
    control: bool,
    resume_tx: mpsc::Sender<ResumeRequest>,
}

impl ActiveSession {
    fn can_resume(&self, identity: &Identity, control: bool) -> bool {
        self.identity_login == identity.login
            && self.identity_tags == identity.tags
            && self.control == control
    }
}

/// A viewer that loses its place learns which device took it. The reason itself stays
/// `replaced`, because released viewers reconnect after any reason they do not know.
const REPLACED_BY: &str = "replaced by ";

fn end_message(reason: &str) -> Value {
    match reason.strip_prefix(REPLACED_BY) {
        Some(device) => json!({"type":"end","reason":"replaced","by":device}),
        None => json!({"type":"end","reason":reason}),
    }
}

async fn stop_session(mut session: ActiveSession, reason: impl Into<String>) -> bool {
    let reason = reason.into();
    session.stop.send_replace(reason.clone());
    match tokio::time::timeout(Duration::from_secs(5), &mut session.task).await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::warn!(%error, reason, "viewer session task failed");
            false
        }
        Err(_) => {
            tracing::warn!(reason, "viewer session teardown timed out");
            // Cancellation drops the owned UDP session and revokes its input.
            session.task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(1), session.task).await;
            false
        }
    }
}

const MAX_PEER_PROBES: usize = 16;
const MAX_IP_PROBES: usize = 32;

#[derive(Default)]
struct PeerCache {
    generation: u64,
    peers: Option<(std::time::Instant, Vec<tailnet::Peer>)>,
}

impl PeerCache {
    fn fresh(&self) -> Option<Vec<tailnet::Peer>> {
        self.peers
            .as_ref()
            .filter(|(time, _)| time.elapsed() < Duration::from_secs(15))
            .map(|(_, peers)| peers.clone())
    }
}

pub struct ServerState {
    #[cfg(feature = "web-viewer")]
    web_viewer: bool,
    hosts: Mutex<PeerCache>,
    hosts_refresh: Mutex<()>,
    peer_probe_slots: Arc<Semaphore>,
    pub config: AgentConfig,
    tailnet: Arc<dyn Tailnet>,
    node: RwLock<Node>,
    /// When Tailscale last described this computer. None before the first answer.
    node_checked: std::sync::Mutex<Option<tokio::time::Instant>>,
    node_refresh: Mutex<()>,
    /// Makes `serve` check Tailscale now.
    tailnet_changed: Arc<tokio::sync::Notify>,
    active: Mutex<Option<ActiveSession>>,
    stopping: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) shutdown_failed: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    udp_starts: std::sync::atomic::AtomicU64,
    #[cfg(all(test, feature = "media"))]
    media_starts: std::sync::atomic::AtomicU64,
    #[cfg(all(test, feature = "udp"))]
    udp_observation: std::sync::Mutex<Option<UdpStartupObservation>>,
    #[cfg(all(test, feature = "media"))]
    media_start_limits: std::sync::Mutex<Vec<crate::adaptive::ViewerLimits>>,
}

impl ServerState {
    pub fn new(config: AgentConfig, tailnet: Arc<dyn Tailnet>) -> Arc<Self> {
        Self::new_with_bench_host(config, tailnet)
    }

    fn new_with_bench_host(config: AgentConfig, tailnet: Arc<dyn Tailnet>) -> Arc<Self> {
        if dev_user().is_some() {
            tracing::warn!(target: "nanoctl::status",
                "DANGER: NANOCTL_DEV_LOOPBACK_USER enabled: loopback authentication and loopback ICE are trusted. DEVELOPMENT ONLY."
            );
        }
        #[cfg(feature = "udp")]
        crate::codec::set_host_preference(config.quality.codec);
        Arc::new(Self {
            #[cfg(feature = "web-viewer")]
            web_viewer: crate::labs::active().contains(crate::labs::WEB_VIEWER),
            hosts: Mutex::new(PeerCache::default()),
            hosts_refresh: Mutex::new(()),
            peer_probe_slots: Arc::new(Semaphore::new(MAX_IP_PROBES)),
            config,
            tailnet,
            node: RwLock::new(Node::default()),
            node_checked: std::sync::Mutex::new(None),
            node_refresh: Mutex::new(()),
            tailnet_changed: Arc::new(tokio::sync::Notify::new()),
            active: Mutex::new(None),
            stopping: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            shutdown_failed: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            udp_starts: std::sync::atomic::AtomicU64::new(0),
            #[cfg(all(test, feature = "media"))]
            media_starts: std::sync::atomic::AtomicU64::new(0),
            #[cfg(all(test, feature = "udp"))]
            udp_observation: std::sync::Mutex::new(None),
            #[cfg(all(test, feature = "media"))]
            media_start_limits: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub async fn stop(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(active) = self.active.lock().await.take() {
            let stopped = stop_session(active, "shutdown").await;
            #[cfg(test)]
            if !stopped {
                self.shutdown_failed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            #[cfg(not(test))]
            let _ = stopped;
        }
    }

    pub async fn invalidate_peer_cache(&self) {
        let mut cache = self.hosts.lock().await;
        cache.generation += 1;
        cache.peers = None;
    }

    async fn discovered_peers(&self, node: &Node) -> Vec<tailnet::Peer> {
        if let Some(peers) = self.hosts.lock().await.fresh() {
            return peers;
        }
        // Keep invalidation independent of the slow status call and probes.
        // Concurrent misses recheck the cache after the first refresh finishes.
        let _refresh = self.hosts_refresh.lock().await;
        let generation = {
            let cache = self.hosts.lock().await;
            if let Some(peers) = cache.fresh() {
                return peers;
            }
            cache.generation
        };
        match self.tailnet.peers().await {
            Ok(candidates) => {
                let mut probe_tasks = tokio::task::JoinSet::new();
                let mut peers = Vec::new();
                for peer in candidates.into_iter().filter(|p| {
                    !p.ips.iter().any(|ip| node.ips.contains(ip))
                        && (node.dns_name.is_empty() || p.dns_name != node.dns_name)
                }) {
                    probe_tasks.spawn(probe_peer(
                        peer,
                        self.config.tailnet.port,
                        self.peer_probe_slots.clone(),
                    ));
                    if probe_tasks.len() >= MAX_PEER_PROBES
                        && let Some(Ok(Some(peer))) = probe_tasks.join_next().await
                    {
                        peers.push(peer);
                    }
                }
                while let Some(result) = probe_tasks.join_next().await {
                    if let Ok(Some(peer)) = result {
                        peers.push(peer);
                    }
                }
                peers.sort_by(|a, b| a.host_name.cmp(&b.host_name));
                let mut cache = self.hosts.lock().await;
                if cache.generation == generation {
                    cache.peers = Some((std::time::Instant::now(), peers.clone()));
                }
                peers
            }
            Err(error) => {
                tracing::warn!(%error, "tailnet peer discovery failed; invalidating peer cache");
                self.invalidate_peer_cache().await;
                Vec::new()
            }
        }
    }

    async fn info(&self, identity: &Identity, control: bool) -> Value {
        let remote_input = self.config.features.remote_input && control;
        let clipboard = self.config.features.clipboard && remote_input;
        let system_audio = self.config.features.system_audio;
        let encoder = self.config.quality.encoder;
        let capability_task = tokio::task::spawn_blocking(move || {
            serde_json::to_value(crate::platform::capabilities(
                remote_input,
                clipboard,
                system_audio,
                encoder,
            ))
            .unwrap()
        });
        #[cfg(feature = "media")]
        crate::media::ensure_codecs_probed_async(encoder).await;
        let mut capabilities = capability_task
            .await
            .expect("platform capability task failed");
        capabilities["displaySelection"] = json!(cfg!(feature = "media"));
        capabilities["liveRecording"] = json!(true);
        capabilities["bypassLimits"] = json!(true);
        capabilities["mouseSideButtons"] = json!(true);
        capabilities["savedRecordings"] = json!(true);
        capabilities["route"] = json!(cfg!(feature = "udp"));
        capabilities["directConnection"] =
            json!(cfg!(feature = "udp") && self.config.features.direct_connection);
        // Lets a phone log say which experiments were on.
        capabilities["labs"] = json!(crate::labs::active());
        capabilities["binaryWebSocketInput"] = json!(cfg!(feature = "udp"));
        capabilities["sequencedInput"] = json!(cfg!(feature = "udp") && cfg!(feature = "media"));
        capabilities["sequencedInputRecovery"] =
            json!(cfg!(feature = "udp") && cfg!(feature = "media"));
        capabilities["sequencedWheelInput"] =
            json!(cfg!(feature = "udp") && cfg!(feature = "media"));
        capabilities["sequencedTextInput"] =
            json!(cfg!(feature = "udp") && cfg!(feature = "media"));
        let node = self.node.read().await;
        let payload = json!({
            "hostName": host_display_name(&node), "platform":crate::platform::PLATFORM,
            "version":env!("CARGO_PKG_VERSION"), "displays":capabilities["displays"],
            "remoteInput": capabilities["remoteInput"], "capabilities":capabilities,
            "udpTransport": cfg!(feature = "media"),
            "dangerouslyLogEverything": crate::recording::active().is_some(),
            "viewer":{"identity":identity,"mayControl":control}
        });
        payload
    }

    async fn set_node(&self, node: Node) -> bool {
        let changed = *self.node.read().await != node;
        if changed {
            *self.node.write().await = node;
        }
        *self.node_checked.lock().unwrap() = Some(tokio::time::Instant::now());
        changed
    }

    /// Access depends on who owns this computer, and a new owner or tag doesn't
    /// always change its address. So a connecting viewer never relies on an
    /// answer older than `NODE_MAX_AGE`.
    async fn refresh_stale_node(&self) -> Result<()> {
        let stale = || {
            self.node_checked
                .lock()
                .unwrap()
                .is_some_and(|checked| checked.elapsed() >= NODE_MAX_AGE)
        };
        if !stale() {
            return Ok(());
        }
        let _refresh = self.node_refresh.lock().await;
        if !stale() {
            return Ok(());
        }
        match self.tailnet.status().await {
            Ok(node) => {
                if self.set_node(node).await {
                    self.tailnet_changed.notify_one();
                }
                Ok(())
            }
            Err(error) => {
                self.tailnet_changed.notify_one();
                Err(error)
            }
        }
    }

    async fn authenticate(
        &self,
        peer: SocketAddr,
        headers: &HeaderMap,
        ws: bool,
        tls: bool,
    ) -> Result<(Identity, bool)> {
        let identity = if peer.ip().is_loopback() {
            let login = if self.config.tailnet.serve_loopback {
                headers
                    .get("Tailscale-User-Login")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            } else {
                None
            }
            .or_else(dev_user);
            let Some(login) = login.filter(|login| !login.is_empty()) else {
                bail!("identity=anonymous: loopback requires tailscale serve identity");
            };
            Identity {
                login,
                ..Default::default()
            }
        } else {
            if !tailnet::is_tailnet_ip(peer.ip()) {
                bail!("identity=anonymous: not a tailnet address");
            }
            let (identity, refreshed) =
                tokio::join!(self.tailnet.whois(peer), self.refresh_stale_node());
            if let Err(error) = refreshed {
                bail!("identity=unknown: tailscale status failed: {error:#}");
            }
            match identity {
                Ok(identity) => identity,
                Err(_) => {
                    self.tailnet.invalidate_whois(peer.ip()).await;
                    self.invalidate_peer_cache().await;
                    bail!("identity=unknown: tailscale whois failed");
                }
            }
        };
        let node = self.node.read().await.clone();
        let label = format!("identity={} tags={:?}", identity.login, identity.tags);
        if !valid_host(headers, &node, peer.ip().is_loopback()) {
            bail!("{label}: invalid Host");
        }
        let serve = peer.ip().is_loopback()
            && self.config.tailnet.serve_loopback
            && headers.get("Tailscale-User-Login").is_some();
        if ws && !valid_origin(headers, tls, serve) {
            bail!("{label}: invalid WebSocket Origin");
        }
        let Some(control) =
            tailnet::authorize(&self.config.tailnet, &node, &identity).or_else(|| {
                if peer.ip().is_loopback() && dev_user().as_deref() == Some(identity.login.as_str())
                {
                    Some(true)
                } else {
                    None
                }
            })
        else {
            if !peer.ip().is_loopback() {
                self.tailnet.invalidate_whois(peer.ip()).await;
            }
            bail!("{label}: access denied by tailnet policy");
        };
        Ok((identity, control))
    }
}

pub fn dev_user() -> Option<String> {
    std::env::var("NANOCTL_DEV_LOOPBACK_USER")
        .ok()
        .filter(|user| !user.is_empty())
}

pub fn valid_host(headers: &HeaderMap, node: &Node, loopback: bool) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
    else {
        return false;
    };
    let Ok(authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }
    let name = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if let Ok(ip) = name.parse::<IpAddr>() {
        return node.ips.contains(&ip) || (loopback && ip.is_loopback());
    }
    (!node.dns_name.is_empty() && name.eq_ignore_ascii_case(&node.dns_name))
        || (!node.host_name.is_empty() && name.eq_ignore_ascii_case(&node.host_name))
        || (loopback && name.eq_ignore_ascii_case("localhost"))
}

pub fn valid_origin(headers: &HeaderMap, tls: bool, serve: bool) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let scheme = if tls { "https" } else { "http" };
    origin == format!("{scheme}://{host}")
        || (serve && (origin == format!("https://{host}") || origin == format!("http://{host}")))
}

#[cfg(feature = "media")]
fn clipboard_routes() -> Router<Arc<ServerState>> {
    use crate::clipboard_image::{MAX_BYTES, PATH};
    Router::new().route(
        PATH,
        get(offered_image)
            .put(receive_image)
            .layer(axum::extract::DefaultBodyLimit::max(MAX_BYTES)),
    )
}

#[cfg(not(feature = "media"))]
fn clipboard_routes() -> Router<Arc<ServerState>> {
    Router::new()
}

/// Pictures need the permission that clipboard text needs, and the Lab.
#[cfg(feature = "media")]
async fn may_share_images(
    state: &ServerState,
    peer: SocketAddr,
    headers: &HeaderMap,
    tls: bool,
) -> Result<(), Response> {
    let features = &state.config.features;
    if !crate::labs::active().contains(crate::labs::CLIPBOARD)
        || !features.clipboard
        || !features.remote_input
    {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    match state.authenticate(peer, headers, false, tls).await {
        Ok((_, true)) => Ok(()),
        Ok((identity, false)) => Err(forbidden(anyhow::anyhow!(
            "identity={}: the clipboard requires control permission",
            identity.login
        ))),
        Err(error) => Err(forbidden(error)),
    }
}

#[cfg(feature = "media")]
async fn offered_image(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = may_share_images(&state, peer, &headers, tls).await {
        return refused;
    }
    match crate::clipboard_image::offered() {
        Some(image) => (
            [
                (header::CONTENT_TYPE, "image/png".to_owned()),
                (header::ETAG, format!("\"{}\"", image.id)),
            ],
            image.png,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "no picture copied\n").into_response(),
    }
}

#[cfg(feature = "media")]
async fn receive_image(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = may_share_images(&state, peer, &headers, tls).await {
        return refused;
    }
    let unpacked =
        tokio::task::spawn_blocking(move || crate::clipboard_image::Image::unpack(&body)).await;
    let image = match unpacked {
        Ok(Ok(image)) => image,
        Ok(Err(error)) => {
            return (StatusCode::BAD_REQUEST, format!("{error:#}\n")).into_response();
        }
        Err(error) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("{error}\n")).into_response();
        }
    };
    let Some(clipboard) = crate::clipboard::backend() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no clipboard\n").into_response();
    };
    // The viewer pastes as soon as this answers.
    if clipboard.set_image(image).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::CONFLICT, "the clipboard is busy\n").into_response()
    }
}

pub fn router(state: Arc<ServerState>, tls: bool) -> Router {
    let router = Router::new();
    #[cfg(feature = "web-viewer")]
    let router = if state.web_viewer && (tls || dev_user().is_some()) {
        router
            .route("/", get(viewer))
            .route("/viewer", get(viewer))
            .route("/viewer.js", get(viewer))
            .route("/audio.js", get(viewer))
            .route("/controls.js", get(viewer))
            .route("/fec.js", get(viewer))
            .route("/controllers.js", get(viewer))
            .route("/dualsense.js", get(viewer))
            .route("/recorder.js", get(viewer))
    } else {
        router
    };
    router
        .route("/v1/info", get(info))
        .route("/v1/debug", get(debug_report))
        .route(
            "/v1/diagnostics/client-log",
            axum::routing::post(client_log).layer(axum::extract::DefaultBodyLimit::max(
                crate::recording::MAX_PHONE_CHUNK,
            )),
        )
        .route("/v1/diagnostics/recordings", get(recordings))
        .route("/v1/diagnostics/recordings/{id}/{from}", get(recording))
        .merge(clipboard_routes())
        .route("/v1/hosts", get(hosts))
        .route("/v1/connect", get(connect))
        .with_state(state)
        .layer(Extension(tls))
        .layer(middleware::from_fn(security_headers))
}

#[cfg(feature = "web-viewer")]
async fn viewer(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = state.authenticate(peer, &headers, false, tls).await {
        return forbidden(error);
    }
    let script = match uri.path() {
        "/viewer.js" => Some(include_str!("web_viewer/viewer.js")),
        "/audio.js" => Some(include_str!("web_viewer/audio.js")),
        "/controls.js" => Some(include_str!("web_viewer/controls.js")),
        "/fec.js" => Some(include_str!("web_viewer/fec.js")),
        "/dualsense.js" => Some(include_str!("web_viewer/dualsense.js")),
        "/controllers.js" => Some(include_str!("web_viewer/controllers.js")),
        "/recorder.js" => Some(include_str!("web_viewer/recorder.js")),
        _ => None,
    };
    if let Some(script) = script {
        return ([(header::CONTENT_TYPE, "text/javascript")], script).into_response();
    }
    // QUIC uses a different, ephemeral port for each authenticated path.
    let mut page = axum::response::Html(include_str!("web_viewer/index.html")).into_response();
    page.headers_mut().insert(header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'self' https:; base-uri 'none'; frame-ancestors 'none'".parse().unwrap());
    page
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers.insert(header::X_FRAME_OPTIONS, "DENY".parse().unwrap());
    headers.entry(header::CONTENT_SECURITY_POLICY).or_insert("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'".parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    response
}

fn forbidden(error: anyhow::Error) -> Response {
    (StatusCode::FORBIDDEN, format!("{error}\n")).into_response()
}

fn host_url(node: &Node, port: u16, tls: bool) -> String {
    let url = tailnet::urls(node, port)
        .into_iter()
        .next()
        .unwrap_or_default();
    if tls {
        url.replacen("http://", "https://", 1)
    } else {
        url
    }
}

fn host_display_name(node: &Node) -> String {
    if !node.host_name.is_empty() {
        return node.host_name.clone();
    }
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .unwrap_or_else(|| "nanoctl host".into())
}

fn self_host(node: &Node, port: u16, tls: bool, loopback: bool) -> Value {
    let mut url = host_url(node, port, tls);
    if url.is_empty() && loopback {
        let scheme = if tls { "https" } else { "http" };
        url = format!("{scheme}://127.0.0.1:{port}/");
    }
    json!({
        "hostName": host_display_name(node),
        "dnsName": node.dns_name,
        "os": crate::platform::PLATFORM,
        "online": true,
        "url": url,
    })
}

async fn probe_peer(
    mut peer: tailnet::Peer,
    port: u16,
    probe_slots: Arc<Semaphore>,
) -> Option<tailnet::Peer> {
    if !peer.online || peer.ips.is_empty() {
        return None;
    }
    // Race all candidate IPs (IPv4 and IPv6) in parallel so an unreachable
    // address family never adds a sequential 400ms wait before trying the other.
    let mut probes = tokio::task::JoinSet::new();
    for &ip in &peer.ips {
        let probe_slots = probe_slots.clone();
        probes.spawn(async move {
            let _slot = probe_slots.acquire().await.ok()?;
            tokio::time::timeout(
                Duration::from_millis(400),
                tokio::net::TcpStream::connect(SocketAddr::new(ip, port)),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .map(|_| ip)
        });
    }
    while let Some(result) = probes.join_next().await {
        if let Ok(Some(winning_ip)) = result {
            probes.abort_all();
            if let Some(pos) = peer.ips.iter().position(|ip| *ip == winning_ip) {
                peer.ips.swap(0, pos);
            }
            return Some(peer);
        }
    }
    None
}

async fn hosts(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = state.authenticate(peer, &headers, false, tls).await {
        return forbidden(error);
    }
    let node = state.node.read().await.clone();
    let mut discovered = Vec::new();
    if state.config.tailnet.discover_peers {
        discovered = state.discovered_peers(&node).await;
    }
    let hosts: Vec<_> = discovered
        .into_iter()
        .map(|p| {
            let url = host_url(
                &Node {
                    dns_name: p.dns_name.clone(),
                    ips: p.ips,
                    ..Default::default()
                },
                state.config.tailnet.port,
                tls,
            );
            json!({
                "hostName": p.host_name,
                "dnsName": p.dns_name,
                "os": p.os,
                "online": p.online,
                "url": url,
            })
        })
        .collect();
    axum::Json(json!({
        "self": self_host(&node, state.config.tailnet.port, tls, peer.ip().is_loopback()),
        "hosts": hosts,
    }))
    .into_response()
}

async fn info(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
) -> Response {
    match state.authenticate(peer, &headers, false, tls).await {
        Ok((identity, control)) => axum::Json(state.info(&identity, control).await).into_response(),
        Err(error) => forbidden(error),
    }
}

/// The host half of the viewer's "Copy debug info", limited to viewers that may control.
async fn debug_report(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
) -> Response {
    match state.authenticate(peer, &headers, false, tls).await {
        Ok((_, true)) => {
            let node = state.node.read().await.clone();
            (
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                crate::privacy::Scrubber::for_tailnet(&*state.tailnet)
                    .await
                    .text(&crate::diagnostics::viewer_report(&state.config, node).await),
            )
                .into_response()
        }
        Ok((identity, false)) => forbidden(anyhow::anyhow!(
            "identity={}: the debug report requires control permission",
            identity.login
        )),
        Err(error) => forbidden(error),
    }
}

#[derive(serde::Deserialize)]
struct ClientLog {
    recording: u64,
    offset_ms: i64,
    #[serde(default)]
    done: bool,
}

/// Part of a phone's event log, sent after a recording stops. The first line
/// says which recording it belongs to. An empty body only returns the host
/// time, which the phone uses to compare clocks.
async fn client_log(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    match state.authenticate(peer, &headers, false, tls).await {
        Ok((_, true)) => {
            if body.is_empty() {
                return axum::Json(json!({"epochMs": crate::recording::epoch_ms(), "gzip": true}))
                    .into_response();
            }
            let stored = tokio::task::spawn_blocking(move || {
                let body = crate::recording::unpack(&body)?;
                let (part, lines) = body.split_once('\n').unwrap_or((&body, ""));
                let part: ClientLog = serde_json::from_str(part)?;
                crate::recording::append_phone(part.recording, part.offset_ms, part.done, lines)
            })
            .await;
            match stored {
                Ok(Ok(lines)) => axum::Json(json!({"accepted": lines})).into_response(),
                Ok(Err(error)) => (StatusCode::BAD_REQUEST, format!("{error:#}\n")).into_response(),
                Err(error) => {
                    (StatusCode::INTERNAL_SERVER_ERROR, format!("{error}\n")).into_response()
                }
            }
        }
        Ok((identity, false)) => forbidden(anyhow::anyhow!(
            "identity={}: diagnostic upload requires control permission",
            identity.login
        )),
        Err(error) => forbidden(error),
    }
}

/// Recordings that a viewer can copy. They hold what the debug report holds, and more.
async fn recordings(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = may_copy_recordings(&state, peer, &headers, tls).await {
        return refused;
    }
    match tokio::task::spawn_blocking(crate::recording::saved).await {
        Ok(Ok(list)) => axum::Json(list).into_response(),
        Ok(Err(error)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}\n")).into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error}\n")).into_response(),
    }
}

/// One part of a recording, starting at byte `from`. An empty answer is its end.
async fn recording(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    axum::extract::Path((id, from)): axum::extract::Path<(u64, u64)>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = may_copy_recordings(&state, peer, &headers, tls).await {
        return refused;
    }
    match tokio::task::spawn_blocking(move || crate::recording::read_saved(id, from)).await {
        Ok(Ok(Some(bytes))) => {
            ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
        }
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, "no such recording\n").into_response(),
        Ok(Err(error)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}\n")).into_response()
        }
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{error}\n")).into_response(),
    }
}

async fn may_copy_recordings(
    state: &ServerState,
    peer: SocketAddr,
    headers: &HeaderMap,
    tls: bool,
) -> Result<(), Response> {
    match state.authenticate(peer, headers, false, tls).await {
        Ok((_, true)) => Ok(()),
        Ok((identity, false)) => Err(forbidden(anyhow::anyhow!(
            "identity={}: recordings require control permission",
            identity.login
        ))),
        Err(error) => Err(forbidden(error)),
    }
}

async fn connect(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(tls): Extension<bool>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let web = uri
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "web=1"));
    #[cfg(feature = "web-viewer")]
    let web_enabled = state.web_viewer;
    #[cfg(not(feature = "web-viewer"))]
    let web_enabled = false;
    if web && !web_enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (identity, control) = match state.authenticate(peer, &headers, true, tls).await {
        Ok(result) => result,
        Err(error) => return forbidden(error),
    };
    #[cfg(feature = "web-viewer")]
    let browser = if web {
        if !(tls || (peer.ip().is_loopback() && dev_user().is_some())) {
            return forbidden(anyhow::anyhow!("The web viewer requires HTTPS"));
        }
        let Some(origin) = headers.get(header::ORIGIN).cloned() else {
            return StatusCode::FORBIDDEN.into_response();
        };
        // The native UDP session is IPv4. A browser may have reached the
        // HTTPS listener over IPv6, so offer QUIC on the same address family.
        let bind_ip = if peer.ip().is_loopback() {
            Some(peer.ip())
        } else {
            state
                .node
                .read()
                .await
                .ips
                .iter()
                .copied()
                .find(|ip| ip.is_ipv4() == peer.is_ipv4() && tailnet::is_tailnet_ip(*ip))
        };
        let Some(bind_ip) = bind_ip else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        Some(crate::web_viewer::Viewer {
            bind_ip,
            peer: peer.ip(),
            origin,
        })
    } else {
        None
    };
    let resume_token = parse_resume_token(uri.query());
    let udp_offer = parse_udp_offer(uri.query());
    #[cfg(feature = "web-viewer")]
    if browser.is_some() && (udp_offer.is_none() || resume_token.is_some()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let startup_limits = udp_query_viewer_limits(uri.query());
    ws.max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |mut socket| async move {
            if let Some(token) = resume_token {
                let pending = {
                    let active = state.active.lock().await;
                    if state.stopping.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    active.as_ref().and_then(|current| {
                        current
                            .can_resume(&identity, control)
                            .then(|| current.resume_tx.clone())
                    })
                };
                if let Some(resume_tx) = pending {
                    let (reply_tx, reply_rx) = oneshot::channel();
                    match resume_tx.try_send(ResumeRequest {
                        token,
                        socket,
                        reply: reply_tx,
                    }) {
                        Ok(()) => {
                            match tokio::time::timeout(Duration::from_secs(1), reply_rx).await {
                                Ok(Ok(Ok(()))) => return,
                                Ok(Ok(Err(returned))) => {
                                    socket = returned;
                                }
                                Ok(Err(_)) | Err(_) => return,
                            }
                        }
                        Err(mpsc::error::TrySendError::Full(req))
                        | Err(mpsc::error::TrySendError::Closed(req)) => {
                            socket = req.socket;
                        }
                    }
                }
            }
            let mut active = state.active.lock().await;
            if state.stopping.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            if let Some(previous) = active.take() {
                // Do not await the old session's teardown here: it can take
                // seconds or hang on a dead transport, and this lock is held
                // for the whole wait — so every reconnect wedged before the
                // new session even existed (no hello, no ICE, exactly the
                // field failure). The stop signal already started its exit;
                // let it finish in the background.
                let by = format!("{REPLACED_BY}{}", identity.device_name);
                tokio::spawn(stop_session(previous, by));
            }
            let (stop, receiver) = watch::channel(String::new());
            let (resume_tx, resume_rx) = mpsc::channel(2);
            let session_state = state.clone();
            let identity_login = identity.login.clone();
            let identity_tags = identity.tags.clone();
            #[cfg(all(feature = "media", windows))]
            let viewer = crate::tray::Viewer::new(&identity, control, stop.clone());
            *active = Some(ActiveSession {
                stop,
                identity_login,
                identity_tags,
                control,
                resume_tx,
                task: tokio::spawn(async move {
                    session(
                        socket,
                        session_state,
                        identity,
                        control,
                        receiver,
                        #[cfg(all(feature = "media", windows))]
                        viewer,
                        resume_rx,
                        udp_offer,
                        startup_limits,
                        #[cfg(feature = "web-viewer")]
                        browser,
                    )
                    .await;
                }),
            });
        })
        .into_response()
}

async fn send(socket: &mut WebSocket, value: Value) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(3),
        socket.send(Message::Text(value.to_string().into())),
    )
    .await??;
    Ok(())
}

/// Logs whether video goes straight to the viewer or through a relay. Tailscale
/// often starts on a relay and finds the direct path a moment later.
fn log_tailscale_path(tailnet: Arc<dyn Tailnet>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        match tailnet.paths().await {
            Ok(paths) => tracing::info!(active_devices = ?paths, "Tailscale path"),
            Err(error) => tracing::info!(%error, "Tailscale path unknown"),
        }
    });
}

async fn recv_ws(
    socket: &mut Option<WebSocket>,
) -> Option<std::result::Result<Message, axum::Error>> {
    match socket {
        Some(ws) => ws.recv().await,
        None => std::future::pending().await,
    }
}

/// Capture reports the actual target only after the switch attempt completes.
#[derive(Clone, Debug)]
pub(crate) struct DisplaySelectionResult {
    pub requested_id: String,
    pub selected_id: String,
    pub accepted: bool,
}

impl DisplaySelectionResult {
    fn message(&self, requested: bool) -> Option<Value> {
        requested.then(|| {
            json!({
                "type": "display",
                "requestedId": self.requested_id,
                "selectedId": self.selected_id,
                "accepted": self.accepted,
            })
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn session(
    socket: WebSocket,
    state: Arc<ServerState>,
    identity: Identity,
    control: bool,
    mut stop: watch::Receiver<String>,
    #[cfg(all(feature = "media", windows))] viewer: crate::tray::Viewer,
    mut resume_rx: mpsc::Receiver<ResumeRequest>,
    #[cfg_attr(not(feature = "udp"), allow(unused_variables))] udp_offer: Option<UdpOffer>,
    #[cfg_attr(not(feature = "udp"), allow(unused_variables))]
    startup_limits: crate::adaptive::ViewerLimits,
    #[cfg(feature = "web-viewer")] browser: Option<crate::web_viewer::Viewer>,
) {
    let mut socket = Some(socket);
    let id = uuid::Uuid::new_v4().to_string();
    let timeline = crate::timeline::Session::start(&id);
    let mut recorder_session = crate::flight_recorder::set_session_id(&id);
    crate::flight_recorder::record_json("session", "session.start", json!({ "control": control }));

    #[cfg_attr(not(feature = "udp"), allow(unused_variables))]
    let (outgoing, mut messages) = tokio::sync::mpsc::channel::<Value>(64);
    #[cfg(feature = "udp")]
    let (audio_output, _) = watch::channel(None);
    #[cfg(all(feature = "media", target_os = "windows"))]
    let mut audio_selection = state
        .config
        .features
        .system_audio
        .then(crate::audio::OutputSelection::default);
    #[cfg(all(feature = "media", target_os = "windows"))]
    let mut last_audio_message = None;
    #[cfg(all(feature = "media", target_os = "windows"))]
    let mut reports_audio_outputs = false;
    #[cfg(feature = "udp")]
    let mut udp_session: Option<crate::udp_transport::UdpHostSession> = None;
    #[cfg(feature = "media")]
    let mut media: Option<crate::media::VideoPipeline> = None;
    #[cfg(feature = "media")]
    let mut media_budget = MediaRestartBudget::new(2, Duration::from_secs(60));
    let mut display_updates: Option<watch::Receiver<Option<DisplaySelectionResult>>> = None;
    #[cfg_attr(not(feature = "media"), allow(unused_mut))]
    let mut reports_display_selection = false;
    #[cfg(all(feature = "media", feature = "udp"))]
    let mut gate_prestart_media = false;

    #[allow(unused_mut)]
    let mut info = state.info(&identity, control).await;
    #[cfg(all(windows, feature = "media", feature = "udp"))]
    if udp_offer
        .as_ref()
        .is_some_and(|offer| av2_requested(control, &offer.codecs))
        && let Some(codecs) = info["capabilities"]["codecs"].as_array_mut()
    {
        codecs.push(json!("av2"));
    }
    // The viewer must explicitly opt in. Never add CPU AV1 to global capabilities.
    #[cfg(feature = "svt-av1")]
    let software_av1 = if control
        && udp_offer.as_ref().is_some_and(|offer| {
            offer.software_av1 && offer.codecs.first().is_some_and(|c| c == "av1")
        })
        && state.config.quality.encoder != crate::config::EncoderPreference::Hardware
        && matches!(
            state.config.quality.codec,
            crate::config::CodecPreference::Auto | crate::config::CodecPreference::Av1
        ) {
        if crate::codec::host_codecs().contains(&crate::codec::VideoCodec::Av1) {
            true
        } else if matches!(
            tokio::task::spawn_blocking(crate::media::probe_software_av1).await,
            Ok(Ok(()))
        ) {
            if let Some(codecs) = info["capabilities"]["codecs"].as_array_mut() {
                codecs.push(json!("av1"));
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    #[cfg(all(feature = "udp", not(feature = "svt-av1")))]
    let software_av1 = false;
    #[cfg(feature = "udp")]
    let host_system_audio = info
        .pointer("/capabilities/systemAudio")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    #[cfg(all(windows, feature = "media"))]
    let full_color = udp_offer.as_ref().is_some_and(|o| o.full_color)
        && crate::labs::active().contains(crate::labs::FULL_COLOR);
    #[cfg(all(windows, feature = "media"))]
    let mut cursor = udp_offer
        .as_ref()
        .filter(|o| o.cursor)
        .map(|_| crate::remote_cursor::Cursor::default());
    #[cfg(feature = "udp")]
    if let Some(offer) = udp_offer {
        match start_udp_session(
            &state,
            control,
            &offer.codecs,
            software_av1,
            offer.audio,
            host_system_audio,
            outgoing.clone(),
            &audio_output,
        )
        .await
        {
            #[cfg_attr(not(all(windows, feature = "media")), allow(unused_mut))]
            Ok(mut session) => {
                #[cfg(all(windows, feature = "media"))]
                {
                    session.full_color = full_color;
                }
                session.seed_viewer_limits(startup_limits);
                udp_session = Some(session);
                #[cfg(all(feature = "media", feature = "udp"))]
                {
                    gate_prestart_media = true;
                }
            }
            Err(error) => {
                // The client can still fall back to explicit udp-start signaling.
                tracing::warn!(%error, "UDP prestart offer failed");
            }
        }
    }

    #[cfg_attr(not(feature = "udp"), allow(unused_mut))]
    let mut hello = json!({"type":"hello","sessionId":id,"host":info});
    #[cfg(feature = "udp")]
    if let Some(udp) = &udp_session {
        hello["udp"] = udp.ready_payload("udp-ready");
    }
    if send(socket.as_mut().unwrap(), hello).await.is_err() {
        return;
    }
    tracing::info!(target: "nanoctl::status", "Viewer connected");
    #[cfg(all(feature = "media", windows))]
    let _presence = viewer.connected();
    log_tailscale_path(state.tailnet.clone());
    let mut phone_link: Option<crate::recording::PhoneLink> = None;
    let mut recording_sent = None;
    #[cfg(feature = "svt-av1")]
    let mut cpu_reported = false;
    #[cfg(all(feature = "media", feature = "udp"))]
    let mut prestart_connection = if gate_prestart_media {
        udp_session.as_ref().map(|udp| udp.connection_state())
    } else {
        None
    };
    #[cfg(all(feature = "media", feature = "udp"))]
    if gate_prestart_media
        && prestart_connection.as_ref().is_some_and(|state_rx| {
            *state_rx.borrow() == crate::udp_transport::ConnectionState::Connected
        })
        && let Some(udp) = &udp_session
    {
        display_updates = Some(udp.display_selection_feedback_sender().subscribe());
        media = Some(spawn_session_media(udp, &state));
        gate_prestart_media = false;
        prestart_connection = None;
    }
    #[cfg(feature = "web-viewer")]
    let browser_session = browser.is_some();
    #[cfg(not(feature = "web-viewer"))]
    let browser_session = false;
    let mut web_paths = tokio::task::JoinSet::<()>::new();
    #[cfg(feature = "web-viewer")]
    if let Some(viewer) = browser {
        let Some(udp) = &udp_session else { return };
        let address = SocketAddr::new(udp.bind_ip(), udp.port());
        let tailnet = state.tailnet.clone();
        let outgoing = outgoing.clone();
        let direct_connection = state.config.features.direct_connection;
        web_paths.spawn(async move {
            if let Err(error) = viewer
                .run(address, direct_connection, tailnet, outgoing)
                .await
            {
                tracing::warn!(%error, "Browser transport stopped");
            }
        });
    }
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    #[cfg(all(windows, feature = "media"))]
    let mut pointer_tick = tokio::time::interval(Duration::from_millis(8));
    #[cfg(all(windows, feature = "media"))]
    pointer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let reason = loop {
        #[cfg(all(windows, feature = "media"))]
        let track_pointer = cursor.is_some() && socket.is_some() && media.is_some();
        tokio::select! {
            _ = async {
                #[cfg(all(windows,feature="media"))]
                if track_pointer {
                    pointer_tick.tick().await;
                    return;
                }
                std::future::pending::<()>().await
            } => {
                #[cfg(all(windows,feature="media"))]
                if let (Some(c),Some(pipeline),Some(ws))=(&mut cursor,&media,socket.as_mut())
                    && let Some(message)=c.sample(&pipeline.stats) {
                    let _=send(ws,message).await;
                }
            }
            _ = stop.changed() => { break stop.borrow().clone(); }
            _ = web_paths.join_next(), if browser_session => { break "web-closed".into(); }
            Some(req) = resume_rx.recv() => {
                if browser_session {
                    let _ = req.reply.send(Err(req.socket));
                    continue;
                }
                #[cfg(feature = "udp")]
                let mut req = req;
                #[cfg(feature = "udp")]
                if let Some(udp) = &udp_session
                    && udp.matches_token(&req.token)
                    && !udp.connection_failed()
                    && send(&mut req.socket, udp.ready_payload("udp-resumed")).await.is_ok()
                {
                    // A switch can finish while control is detached. Replay the latest
                    // capture result after udp-resumed so the checkmark catches up.
                    let update = display_updates.as_mut().and_then(|updates| updates.borrow_and_update().clone());
                    if let Some(message) = update.and_then(|update| update.message(reports_display_selection)) {
                        let _ = send(&mut req.socket, message).await;
                    }
                    #[cfg(feature = "svt-av1")]
                    { cpu_reported = false; }
                    #[cfg(all(windows,feature="media"))]
                    if let Some(c)=&mut cursor {*c=Default::default();}
                    socket = Some(req.socket);
                    let _ = req.reply.send(Ok(()));
                    tracing::info!(
                        target: "nanoctl::status",
                        roams = udp.roam_count(),
                        "Viewer control WebSocket resumed without media teardown"
                    );
                    continue;
                }
                let _ = req.reply.send(Err(req.socket));
            }
            prestart_connected = async {
                #[cfg(all(feature = "media", feature = "udp"))]
                {
                    let Some(state_rx) = prestart_connection.as_mut() else {
                        return std::future::pending::<bool>().await;
                    };
                    loop {
                        if *state_rx.borrow() == crate::udp_transport::ConnectionState::Connected {
                            return true;
                        }
                        if state_rx.changed().await.is_err() {
                            return false;
                        }
                    }
                }
                #[cfg(not(all(feature = "media", feature = "udp")))]
                std::future::pending::<bool>().await
            } => {
                #[cfg(all(feature = "media", feature = "udp"))]
                {
                    if prestart_connected
                        && gate_prestart_media
                        && media.is_none()
                        && let Some(udp) = &udp_session
                    {
                        display_updates = Some(udp.display_selection_feedback_sender().subscribe());
                        media = Some(spawn_session_media(udp, &state));
                    }
                    gate_prestart_media = false;
                    prestart_connection = None;
                }
                #[cfg(not(all(feature = "media", feature = "udp")))]
                let _ = prestart_connected;
            }
            update = async {
                let Some(updates) = display_updates.as_mut() else {
                    return std::future::pending::<Option<DisplaySelectionResult>>().await;
                };
                updates.changed().await.ok()?;
                updates.borrow_and_update().clone()
            } => {
                let Some(update) = update else {
                    display_updates = None;
                    continue;
                };
                // Older viewers reject unknown message types. Only reply after opt-in.
                if let Some(message) = update.message(reports_display_selection)
                    && let Some(ws) = socket.as_mut()
                    && send(ws, message).await.is_err()
                {
                    socket = None;
                }
            }
            message = messages.recv() => {
                if let Some(message) = message
                    && let Some(ws) = socket.as_mut()
                    && send(ws, message).await.is_err()
                {
                    #[cfg(feature = "udp")]
                    if udp_session.is_some() {
                        socket = None;
                        tracing::info!(target: "nanoctl::status", "Control WebSocket detached; keeping UDP session alive for resume");
                        continue;
                    }
                    break "disconnected".into();
                }
            }
            _ = tick.tick() => {
                #[cfg(feature = "media")]
                if let Some(pipeline) = &media {
                    pipeline.stats.sample_timeline(&timeline);
                }
                if recorder_session.is_none() {
                    recorder_session = crate::flight_recorder::set_session_id(&id);
                }
                #[cfg(feature = "svt-av1")]
                if software_av1 && let Some(pipeline) = &media && let Some(ws) = socket.as_mut() {
                    let cpu = pipeline.stats.software_av1.load(std::sync::atomic::Ordering::Relaxed);
                    if cpu != cpu_reported && send(ws, json!({"type":"av1-encoder","software":cpu})).await.is_ok() {
                        cpu_reported = cpu;
                    }
                }
                // Resend after a resume too, because the change can happen
                // while the control socket is detached.
                let recording = crate::recording::active();
                if phone_link.is_some()
                    && recording_sent != Some(recording)
                    && let Some(ws) = socket.as_mut()
                {
                    if send(ws, crate::recording::message(recording)).await.is_ok() {
                        recording_sent = Some(recording);
                    } else {
                        socket = None;
                    }
                }
                #[cfg(all(feature = "media", target_os = "windows"))]
                if let Some(selection) = &mut audio_selection {
                    selection.refresh(crate::audio::outputs());
                    let message = audio_output_state(selection, &audio_output);
                    if reports_audio_outputs
                        && last_audio_message.as_ref() != Some(&message)
                        && let Some(ws) = socket.as_mut()
                    {
                        if send(ws, message.clone()).await.is_err() {
                            if udp_session.is_some() {
                                socket = None;
                                continue;
                            }
                            break "disconnected".into();
                        }
                        last_audio_message = Some(message);
                    }
                }
                #[cfg(feature = "media")]
                if media.as_ref().is_some_and(|media| media.is_finished()) {
                    let delivery = media.as_ref().and_then(|pipeline| *pipeline.stats.video_delivery.lock().unwrap());
                    if let Some(finished) = media.take() && let Err(error) = finished.finish().await {
                        if crate::media::is_video_delivery_unavailable(&error) { break "media-failed".into(); }
                        tracing::warn!(%error, "media pipeline failed");
                    }
                    let restart_allowed = media_budget.record_failure(delivery);
                    crate::flight_recorder::record_json(
                        "system",
                        "system.media_restart_budget",
                        json!({
                            "allowed": restart_allowed,
                            "hadDelivery": delivery.is_some(),
                        }),
                    );
                    if !restart_allowed { break "media-failed".into(); }
                    if let Some(udp) = &udp_session {
                        media = Some(spawn_session_media(udp, &state));
                    }
                }
                #[cfg(feature = "udp")]
                if let Some(udp) = &udp_session && udp.connection_failed() {
                    break "connection-failed".into();
                }
            }
            message = recv_ws(&mut socket) => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    #[cfg(feature = "udp")]
                    Some(Ok(Message::Binary(bytes))) => {
                        if let Some(udp) = &udp_session {
                            udp.handle_reliable_control_bytes(bytes).await;
                        }
                        continue;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                    _ => {
                        if browser_session { break "disconnected".into(); }
                        #[cfg(feature = "udp")]
                        if udp_session.as_ref().is_some_and(|udp| !udp.connection_failed()) {
                            socket = None;
                            tracing::info!(target: "nanoctl::status", "Control WebSocket detached; keeping UDP session alive for resume");
                            continue;
                        }
                        break "disconnected".into();
                    }
                };
                let message: Value = match serde_json::from_str(&text) { Ok(value) => value, Err(_) => break "invalid-message".into() };
                if crate::flight_recorder::enabled() {
                    let msg_type = message
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    crate::flight_recorder::record_json(
                        "session",
                        "session.ws_rx",
                        json!({
                            "msg_type": msg_type,
                            "byte_len": text.len(),
                        }),
                    );
                }
                if message["type"] == "end" { break "viewer-ended".into(); }
                if message["type"] == "recording" {
                    phone_link.get_or_insert_with(crate::recording::PhoneLink::new);
                    if control && let Some(enabled) = message["enabled"].as_bool() {
                        crate::recording::request_from_phone(enabled);
                    }
                    recording_sent = None;
                    continue;
                }
                if message["type"] == "select-audio-output" {
                    let Some(requested) = parse_audio_output_id(&message) else {
                        break "invalid-message".into();
                    };
                    #[cfg(all(feature = "media", target_os = "windows"))]
                    if let Some(selection) = &mut audio_selection {
                        selection.refresh(crate::audio::outputs());
                        selection.select(requested);
                        reports_audio_outputs = true;
                        let message = audio_output_state(selection, &audio_output);
                        if let Some(ws) = socket.as_mut()
                            && send(ws, message.clone()).await.is_err()
                        {
                            if udp_session.is_some() {
                                socket = None;
                                continue;
                            }
                            break "disconnected".into();
                        }
                        last_audio_message = Some(message);
                    }
                    #[cfg(not(all(feature = "media", target_os = "windows")))]
                    let _ = requested;
                    continue;
                }
                #[cfg(feature = "media")]
                if message["type"] == "select-display" {
                    let Some(display_id) = message.get("displayId").and_then(Value::as_str)
                        .filter(|id| !id.is_empty() && id.len() <= 128) else {
                        break "invalid-message".into();
                    };
                    if let Some(udp) = &udp_session {
                        reports_display_selection = true;
                        udp.select_display(display_id);
                    }
                    continue;
                }
                #[cfg(feature = "udp")]
                if message["type"] == "udp-start" {
                    if let Some(udp) = &udp_session {
                        let ready = udp.ready_payload("udp-ready");
                        if let Some(ws) = socket.as_mut()
                            && send(ws, ready).await.is_err()
                        {
                            socket = None;
                        }
                        continue;
                    }
                    let codecs: Vec<String> = message
                        .get("codecs")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let wants_audio = message
                        .get("audio")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    match start_udp_session(
                        &state,
                        control,
                        &codecs,
                        software_av1,
                        wants_audio,
                        host_system_audio,
                        outgoing.clone(),
                        &audio_output,
                    )
                    .await
                    {
                        #[cfg_attr(not(all(windows, feature = "media")), allow(unused_mut))]
                        Ok(mut session) => {
                            #[cfg(all(windows, feature = "media"))]
                            {
                                session.full_color = full_color;
                            }
                            let mut limits = udp_start_viewer_limits(&message);
                            limits.max_fps = limits.max_fps.or(startup_limits.max_fps);
                            limits.max_bitrate_kbps = limits.max_bitrate_kbps.or(startup_limits.max_bitrate_kbps);
                            session.seed_viewer_limits(limits);
                            let ready = session.ready_payload("udp-ready");
                            if socket.as_mut().is_none_or(|_| false)
                                || send(socket.as_mut().unwrap(), ready).await.is_err()
                            {
                                session.close().await;
                                break "disconnected".into();
                            }
                            crate::flight_recorder::record_json(
                                "session",
                                "session.udp_ready",
                                json!({
                                    "port": session.port(),
                                    "codec": session.video_codec().id(),
                                    "audio": session.audio_available(),
                                    "mtu": crate::udp_transport::UDP_VIDEO_CHUNK,
                                }),
                            );
                            #[cfg(feature = "media")]
                            {
                                display_updates = Some(session.display_selection_feedback_sender().subscribe());
                                media = Some(spawn_session_media(&session, &state));
                            }
                            udp_session = Some(session);
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "UDP session start failed");
                            break "udp-failed".into();
                        }
                    }
                }
                #[cfg(feature = "udp")]
                if message["type"] == "direct-start" {
                    if let Some(udp) = &mut udp_session
                        && state.config.features.direct_connection
                    {
                        let tailnet = state.tailnet.clone();
                        let viewer = udp.viewer_ip();
                        let relayed = async move {
                            match viewer {
                                Some(ip) => {
                                    matches!(tailnet.route(ip).await, Some(tailnet::Route::Relay(_)))
                                }
                                None => false,
                            }
                        };
                        udp.start_direct(&message, relayed, outgoing.clone());
                    }
                    continue;
                }
                #[cfg(all(feature = "udp", feature = "media"))]
                if message["type"] == "frame-shift" {
                    if let Some(udp) = &udp_session
                        && let Some(micros) = message["micros"].as_i64()
                    {
                        // Only the newest request matters. The pacer bounds it.
                        udp.video_stream()
                            .frame_shift_us
                            .store(micros, std::sync::atomic::Ordering::Relaxed);
                    }
                    continue;
                }
                // The viewer cannot see how Tailscale reaches this host.
                #[cfg(feature = "udp")]
                if message["type"] == "route" {
                    if let Some(ip) = udp_session.as_ref().and_then(|udp| udp.viewer_ip()) {
                        let tailnet = state.tailnet.clone();
                        let outgoing = outgoing.clone();
                        tokio::spawn(async move {
                            if let Some(route) = tailnet.route(ip).await {
                                let _ = outgoing.send(route.message()).await;
                            }
                        });
                    }
                    continue;
                }
                #[cfg(feature = "udp")]
                if message["type"] == "direct-addresses" {
                    if let Some(udp) = &udp_session {
                        udp.direct_viewer_addresses(&message);
                    }
                    continue;
                }
                #[cfg(feature = "udp")]
                if message["type"] == "clipboard" {
                    if let Some(udp) = &udp_session {
                        udp.handle_reliable_control(text.as_bytes()).await;
                    }
                    continue;
                }
                #[cfg(feature = "udp")]
                if message["type"] == "udp-control" {
                    if let Some(udp) = &udp_session {
                        if let Some(encoded) = message.get("base64").and_then(|v| v.as_str()) {
                            use base64::Engine as _;
                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) {
                                udp.handle_reliable_control(&bytes).await;
                            }
                        } else if let Some(text) = message.get("text").and_then(|v| v.as_str()) {
                            udp.handle_reliable_control(text.as_bytes()).await;
                        }
                    }
                    continue;
                }
                #[cfg(feature = "udp")]
                if udp_session.is_some() { break "invalid-message".into(); }
                break "invalid-message".into();
            }
        }
    };
    #[cfg(feature = "web-viewer")]
    web_paths.shutdown().await;
    #[cfg(feature = "media")]
    if let Some(udp) = &udp_session {
        udp.revoke_input();
    }
    #[cfg(feature = "media")]
    if let Some(media) = media {
        media.stop().await;
    }
    #[cfg(feature = "udp")]
    if let Some(udp) = udp_session {
        udp.close().await;
        #[cfg(feature = "media")]
        crate::media::release_session_memory().await;
    }
    if let Some(mut ws) = socket {
        let _ = send(&mut ws, end_message(&reason)).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), ws.send(Message::Close(None))).await;
    }
    // The local debug CLI runs in another process. Keep the final window
    // in the existing rotating log without writing to disk on each tick.
    crate::diagnostics::save_session_samples(&timeline);
    crate::flight_recorder::record_json("session", "session.end", json!({ "reason": reason }));
    tracing::info!(target: "nanoctl::status", %reason, "Viewer disconnected");
}

#[cfg(all(feature = "media", target_os = "windows"))]
fn audio_output_state(
    selection: &crate::audio::OutputSelection,
    output: &watch::Sender<Option<String>>,
) -> Value {
    let effective = selection.effective();
    output.send_if_modified(|current| {
        if *current == effective {
            return false;
        }
        *current = effective;
        true
    });
    json!({"type":"audio-outputs","outputs":selection.outputs,"selectedId":selection.selected})
}

async fn bind_listener(
    addr: SocketAddr,
    ipv4_ready: bool,
    unavailable_ipv6: &mut HashSet<IpAddr>,
    bind: impl AsyncFnOnce(SocketAddr) -> io::Result<tokio::net::TcpListener>,
) -> Option<tokio::net::TcpListener> {
    let ip = addr.ip();
    // Skip unavailable IPv6 listeners (both tailnet and loopback) once IPv4 is ready.
    let can_skip = ip.is_ipv6() && ipv4_ready;
    if !can_skip {
        unavailable_ipv6.remove(&ip);
    } else if unavailable_ipv6.contains(&ip) {
        return None;
    }
    match bind(addr).await {
        Ok(listener) => Some(listener),
        Err(error) => {
            if can_skip && error.kind() == io::ErrorKind::AddrNotAvailable {
                unavailable_ipv6.insert(ip);
                tracing::info!(%addr, %error, "skipping unavailable IPv6 listener; IPv4 is ready");
            } else {
                tracing::warn!(%addr, %error, "cannot bind tailnet listener; will retry");
            }
            None
        }
    }
}

const TAILNET_RETRY_INTERVAL: Duration = Duration::from_secs(3);
const TAILNET_STEADY_INTERVAL: Duration = Duration::from_secs(30);
/// The system reports address changes, so this only catches what it misses.
const TAILNET_FALLBACK_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Tailscale's own state can lag behind its address, so keep checking for a while.
const TAILNET_SETTLE_TIME: Duration = Duration::from_secs(60);
const NODE_MAX_AGE: Duration = Duration::from_secs(30);

/// Each check starts the Tailscale CLI. `settled` means that address events
/// work and that nothing changed for `TAILNET_SETTLE_TIME`.
fn tailnet_poll_interval(
    tailscale_ready: bool,
    settled: bool,
    expected: &HashSet<IpAddr>,
    listener_ready: impl Fn(&IpAddr) -> bool,
) -> Duration {
    let listening = !expected.is_empty() && expected.iter().all(listener_ready);
    match (tailscale_ready, settled) {
        (true, true) if listening => TAILNET_FALLBACK_INTERVAL,
        (true, false) if listening => TAILNET_STEADY_INTERVAL,
        (false, true) => TAILNET_STEADY_INTERVAL,
        _ => TAILNET_RETRY_INTERVAL,
    }
}

/// One change is often reported several times in a row.
async fn wait_for_quiet(changed: &tokio::sync::Notify) {
    for _ in 0..4 {
        if tokio::time::timeout(Duration::from_millis(250), changed.notified())
            .await
            .is_err()
        {
            break;
        }
    }
}

pub async fn serve(state: Arc<ServerState>, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let mut listeners =
        HashMap::<IpAddr, (axum_server::Handle<SocketAddr>, tokio::task::JoinHandle<()>)>::new();
    let mut unavailable_ipv6 = HashSet::new();
    let mut tls_config: Option<axum_server::tls_rustls::RustlsConfig> = None;
    let mut cert_node = String::new();
    let mut cert_checked = None::<tokio::time::Instant>;
    let mut announced_url = None;
    let mut waiting_for_tailscale = false;
    let mut waiting_for_listener = false;
    let listener_stopped = Arc::new(tokio::sync::Notify::new());
    let address_events = crate::address_events::AddressEvents::watch(state.tailnet_changed.clone());
    let mut last_change = tokio::time::Instant::now();
    let mut reason = "start";
    loop {
        if *shutdown.borrow() {
            break;
        }
        let mut wanted = HashSet::new();
        let check_started = std::time::Instant::now();
        let status = state.tailnet.status().await;
        tracing::info!(
            reason,
            took_ms = check_started.elapsed().as_millis() as u64,
            ok = status.is_ok(),
            "checked Tailscale"
        );
        match status {
            Ok(node) => {
                waiting_for_tailscale = false;
                // Before the certificate, which can take a minute: this answer is
                // only as fresh as the moment it arrived.
                if state.set_node(node.clone()).await {
                    last_change = tokio::time::Instant::now();
                }
                // Bind IPv4 tailnet addresses only; UDP media transport already requires
                // IPv4, and IPv6 tailnet addresses frequently fail to bind on Windows hosts.
                wanted.extend(node.ips.iter().copied().filter(IpAddr::is_ipv4));
                if cert_node != node.dns_name
                    || cert_checked.is_none_or(|checked| {
                        checked.elapsed() >= Duration::from_secs(24 * 60 * 60)
                    })
                {
                    let result = tokio::select! {
                        result = crate::tls::prepare(&state.config.tailnet, &node, state.tailnet.as_ref()) => result,
                        _ = shutdown.changed() => break,
                    };
                    if result.config.is_none()
                        && state.config.tailnet.tls != crate::config::TlsMode::Off
                    {
                        tracing::warn!(target: "nanoctl::status", "{}", result.detail);
                    }
                    match (&tls_config, result.config) {
                        (Some(current), Some(config)) => current.reload_from_config(config),
                        (_, next) => {
                            let changed = tls_config.is_some() != next.is_some();
                            tls_config =
                                next.map(axum_server::tls_rustls::RustlsConfig::from_config);
                            if changed {
                                for (_, (stop, task)) in listeners.drain() {
                                    stop.graceful_shutdown(Some(Duration::from_secs(5)));
                                    let _ = task.await;
                                }
                            }
                        }
                    }
                    cert_node = node.dns_name.clone();
                    cert_checked = Some(tokio::time::Instant::now());
                }
            }
            Err(error) => {
                if waiting_for_tailscale {
                    tracing::warn!(%error, "Waiting for Tailscale");
                } else {
                    tracing::warn!(target: "nanoctl::status", %error, "Waiting for Tailscale");
                    waiting_for_tailscale = true;
                }
                state.invalidate_peer_cache().await;
                state.tailnet.invalidate_cache().await;
                if state.set_node(Node::default()).await {
                    last_change = tokio::time::Instant::now();
                }
            }
        }
        if state.config.tailnet.serve_loopback || dev_user().is_some() {
            wanted.insert("127.0.0.1".parse().unwrap());
        }
        let old = listeners
            .keys()
            .copied()
            .filter(|ip| !wanted.contains(ip))
            .collect::<Vec<_>>();
        for ip in old {
            if let Some((stop, task)) = listeners.remove(&ip) {
                stop.graceful_shutdown(Some(Duration::from_secs(5)));
                let _ = task.await;
            }
        }
        unavailable_ipv6.retain(|ip| wanted.contains(ip));
        // Finished tasks no longer own a working listener and must be rebound.
        listeners.retain(|_, (_, task)| !task.is_finished());
        let mut ordered = wanted.iter().copied().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(IpAddr::is_ipv6);
        for ip in ordered {
            if listeners.contains_key(&ip) {
                continue;
            }
            let addr = SocketAddr::new(ip, state.config.tailnet.port);
            let ipv4_ready = ip.is_ipv6()
                && listeners.iter().any(|(other, (_, task))| {
                    other.is_ipv4()
                        && other.is_loopback() == ip.is_loopback()
                        && !task.is_finished()
                });
            let Some(listener) =
                bind_listener(addr, ipv4_ready, &mut unavailable_ipv6, async |addr| {
                    tokio::net::TcpListener::bind(addr).await
                })
                .await
            else {
                continue;
            };
            let tls = if ip.is_loopback() {
                None
            } else {
                tls_config.clone()
            };
            tracing::info!(%addr, tls = tls.is_some(), "tailnet listener ready");
            let app = router(state.clone(), tls.is_some());
            let stop = axum_server::Handle::new();
            let handle = stop.clone();
            let listener = listener.into_std()?;
            let listener_stopped = listener_stopped.clone();
            let task = tokio::spawn(async move {
                let service = app.into_make_service_with_connect_info::<SocketAddr>();
                let result: io::Result<()> = async {
                    if let Some(tls) = tls {
                        axum_server::from_tcp(listener)?
                            .acceptor(
                                axum_server::tls_rustls::RustlsAcceptor::new(tls)
                                    .acceptor(LowLatencyTcpAcceptor),
                            )
                            .handle(handle)
                            .serve(service)
                            .await
                    } else {
                        axum_server::from_tcp(listener)?
                            .acceptor(LowLatencyTcpAcceptor)
                            .handle(handle)
                            .serve(service)
                            .await
                    }
                }
                .await;
                if let Err(error) = result {
                    tracing::warn!(%addr, %error, "listener stopped");
                }
                listener_stopped.notify_one();
            });
            listeners.insert(ip, (stop, task));
        }
        let listener_live = |ip: &IpAddr| {
            listeners
                .get(ip)
                .is_some_and(|(_, task)| !task.is_finished())
        };
        let listener_ready = |ip: &IpAddr| listener_live(ip) || unavailable_ipv6.contains(ip);
        let retrying_bind = wanted.iter().any(|ip| !listener_ready(ip));
        if retrying_bind && !waiting_for_listener {
            tracing::warn!(target: "nanoctl::status", port = state.config.tailnet.port, "Could not open all viewer listeners; retrying");
        }
        waiting_for_listener = retrying_bind;
        let node = state.node.read().await;
        let url = node
            .ips
            .iter()
            .any(listener_live)
            .then(|| crate::tls::viewer_url(&node, state.config.tailnet.port, tls_config.is_some()))
            .flatten();
        if url != announced_url {
            if let Some(url) = &url {
                tracing::info!(target: "nanoctl::status", "Open on a device connected to Tailscale: {url}");
            }
            announced_url = url;
        }
        let next_check = tailnet_poll_interval(
            !waiting_for_tailscale && !node.ips.is_empty(),
            address_events.is_some() && last_change.elapsed() >= TAILNET_SETTLE_TIME,
            &wanted,
            listener_ready,
        );
        drop(node);
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(next_check) => reason = "timer",
            _ = state.tailnet_changed.notified() => {
                wait_for_quiet(&state.tailnet_changed).await;
                last_change = tokio::time::Instant::now();
                reason = "address changed";
            }
            _ = listener_stopped.notified() => {
                reason = "listener stopped";
                // A failed listener must not wait for the steady-state discovery interval.
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(TAILNET_RETRY_INTERVAL) => {}
                }
            }
        }
    }
    for (_, (stop, task)) in listeners {
        stop.graceful_shutdown(Some(Duration::from_secs(5)));
        let _ = task.await;
    }
    Ok(())
}

/// DSCP AF41 (0x22 << 2 = 0x88) for reliable control WebSocket TCP frames
/// (gamepad rumble/LED feedback, reliable control responses).
#[cfg(not(target_os = "windows"))]
const CONTROL_TCP_DSCP_AF41_TOS: u32 = 0x88;

fn tune_control_tcp_socket(stream: &tokio::net::TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    #[cfg(not(target_os = "windows"))]
    {
        let sock = socket2::SockRef::from(stream);
        if let Ok(local) = stream.local_addr() {
            if local.is_ipv4() {
                let _ = sock.set_tos_v4(CONTROL_TCP_DSCP_AF41_TOS);
            } else {
                let _ = sock.set_tclass_v6(CONTROL_TCP_DSCP_AF41_TOS);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // Apple sys/socket.h: SO_NET_SERVICE_TYPE (0x1116) = NET_SERVICE_TYPE_RD (8)
        // keeps WebSocket control/feedback frames out of Best-Effort Wi-Fi queues.
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        const NET_SERVICE_TYPE_RD: libc::c_int = 8;
        let service_type = NET_SERVICE_TYPE_RD;
        unsafe {
            let _ = libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&raw const service_type).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct LowLatencyTcpAcceptor;

impl<S> axum_server::accept::Accept<tokio::net::TcpStream, S> for LowLatencyTcpAcceptor {
    type Stream = tokio::net::TcpStream;
    type Service = S;
    type Future = std::future::Ready<io::Result<(Self::Stream, Self::Service)>>;

    fn accept(&self, stream: tokio::net::TcpStream, service: S) -> Self::Future {
        std::future::ready(tune_control_tcp_socket(&stream).map(|()| (stream, service)))
    }
}

#[cfg(any(feature = "media", test))]
struct MediaRestartBudget {
    max_consecutive: u32,
    healthy_window: Duration,
    consecutive_restarts: u32,
}

#[cfg(any(feature = "media", test))]
impl MediaRestartBudget {
    fn new(max_consecutive: u32, healthy_window: Duration) -> Self {
        Self {
            max_consecutive,
            healthy_window,
            consecutive_restarts: 0,
        }
    }

    /// Returns `true` if the pipeline may restart, `false` if consecutive
    /// failures have exhausted the restart budget.
    fn record_failure(
        &mut self,
        delivery: Option<(std::time::Instant, std::time::Instant)>,
    ) -> bool {
        // Use the pipeline's frame timestamps, not the time its failure is
        // detected. Waiting through a stall cannot restore the restart budget.
        if delivery.is_some_and(|(first, last)| {
            last.saturating_duration_since(first) >= self.healthy_window
        }) {
            self.consecutive_restarts = 0;
        }
        if self.consecutive_restarts >= self.max_consecutive {
            return false;
        }
        self.consecutive_restarts += 1;
        true
    }
}

fn parse_audio_output_id(message: &Value) -> Option<Option<&str>> {
    match message.get("outputId") {
        Some(Value::Null) => Some(None),
        Some(Value::String(id)) => Some(Some(id.as_str())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_start_viewer_limits_reads_optional_caps() {
        let limits = udp_start_viewer_limits(&json!({
            "type": "udp-start",
            "maxFps": 60,
            "maxBitrateKbps": 10_000,
        }));
        assert_eq!(limits.max_fps, Some(60));
        assert_eq!(limits.max_bitrate_kbps, Some(10_000));

        let absent = udp_start_viewer_limits(&json!({"type": "udp-start"}));
        assert_eq!(absent, crate::adaptive::ViewerLimits::default());

        let invalid = udp_start_viewer_limits(&json!({
            "type": "udp-start",
            "maxFps": 70_000,
            "maxBitrateKbps": 10_000,
        }));
        assert_eq!(invalid.max_fps, None);
        assert_eq!(invalid.max_bitrate_kbps, Some(10_000));
    }

    #[test]
    fn query_quality_caps_are_available_without_an_explicit_start() {
        let limits =
            udp_query_viewer_limits(Some("udp=1&codecs=h264&maxFps=30&maxBitrateKbps=500"));
        assert_eq!(limits.max_fps, Some(30));
        assert_eq!(limits.max_bitrate_kbps, Some(500));
        assert_eq!(
            udp_query_viewer_limits(None),
            crate::adaptive::ViewerLimits::default()
        );
        assert_eq!(
            udp_query_viewer_limits(Some("maxFps=70000&maxBitrateKbps=-2")),
            crate::adaptive::ViewerLimits::default()
        );
    }

    #[test]
    fn display_confirmation_reports_capture_target_and_requires_viewer_opt_in() {
        let accepted = DisplaySelectionResult {
            requested_id: "secondary".into(),
            selected_id: "secondary".into(),
            accepted: true,
        };
        let rejected = DisplaySelectionResult {
            requested_id: "unavailable".into(),
            selected_id: "primary".into(),
            accepted: false,
        };
        assert_eq!(
            accepted.message(true),
            Some(json!({
                "type": "display", "requestedId": "secondary",
                "selectedId": "secondary", "accepted": true,
            }))
        );
        assert_eq!(
            rejected.message(true),
            Some(json!({
                "type": "display", "requestedId": "unavailable",
                "selectedId": "primary", "accepted": false,
            }))
        );
        assert!(accepted.message(false).is_none());
        assert!(rejected.message(false).is_none());
    }

    #[tokio::test]
    async fn resume_rejects_changed_control_permissions() {
        let identity = Identity {
            login: "owner@example.com".into(),
            grants: Some(vec![json!({"control": true})]),
            ..Default::default()
        };
        let node = Node::default();
        let config = crate::config::TailnetConfig::default();
        let control = tailnet::authorize(&config, &node, &identity).unwrap();
        let session = ActiveSession {
            stop: watch::channel(String::new()).0,
            task: tokio::spawn(async {}),
            identity_login: identity.login.clone(),
            identity_tags: identity.tags.clone(),
            control,
            resume_tx: mpsc::channel(2).0,
        };
        assert!(session.can_resume(&identity, control));
        let downgraded = Identity {
            grants: Some(vec![json!({"control": false})]),
            ..identity
        };
        let control = tailnet::authorize(&config, &node, &downgraded).unwrap();
        assert!(!control);
        assert!(!session.can_resume(&downgraded, control));
        session.task.await.unwrap();
    }

    #[derive(Default)]
    struct PausedDiscovery {
        calls: std::sync::atomic::AtomicUsize,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    impl Tailnet for PausedDiscovery {
        fn peers(&self) -> tailnet::BoxFuture<'_, Result<Vec<tailnet::Peer>>> {
            Box::pin(async {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.started.notify_one();
                self.release.notified().await;
                Ok(Vec::new())
            })
        }

        fn status(&self) -> tailnet::BoxFuture<'_, Result<Node>> {
            Box::pin(async { Ok(Node::default()) })
        }

        fn whois(&self, _: SocketAddr) -> tailnet::BoxFuture<'_, Result<Identity>> {
            Box::pin(async { Ok(Identity::default()) })
        }
    }

    #[tokio::test]
    async fn concurrent_discovery_misses_share_one_refresh() {
        let tailnet = Arc::new(PausedDiscovery::default());
        let state = ServerState::new(AgentConfig::default(), tailnet.clone());
        let node = Node::default();
        let first = state.discovered_peers(&node);
        let second = state.discovered_peers(&node);
        tokio::pin!(first, second);
        tokio::select! {
            biased;
            _ = &mut first => panic!("discovery must wait for release"),
            () = tailnet.started.notified() => {}
        }
        // Poll the second miss before allowing the first refresh to finish.
        tokio::select! {
            biased;
            _ = &mut second => panic!("discovery must wait for the first refresh"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(tailnet.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        tailnet.release.notify_one();
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_empty() && second.is_empty());
        assert_eq!(tailnet.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn discovery_started_before_invalidation_cannot_repopulate_cache() {
        let tailnet = Arc::new(PausedDiscovery::default());
        let state = ServerState::new(AgentConfig::default(), tailnet.clone());
        let node = Node::default();
        let refresh = state.discovered_peers(&node);
        let invalidate = async {
            tailnet.started.notified().await;
            state.invalidate_peer_cache().await;
            tailnet.release.notify_one();
        };
        tokio::join!(refresh, invalidate);
        assert!(state.hosts.lock().await.peers.is_none());

        tailnet.release.notify_one();
        state.discovered_peers(&node).await;
        assert!(state.hosts.lock().await.peers.is_some());
        assert_eq!(tailnet.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn tailnet_polling_requires_all_expected_listeners() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let ipv4: IpAddr = "100.64.1.2".parse().unwrap();
        let ipv6: IpAddr = "fd7a:115c:a1e0::1".parse().unwrap();
        let expected = HashSet::from([loopback, ipv4, ipv6]);
        let all = vec![loopback, ipv4, ipv6];
        for (tailscale_ready, settled, bound, interval) in [
            (false, false, all.clone(), TAILNET_RETRY_INTERVAL),
            (false, true, all.clone(), TAILNET_STEADY_INTERVAL),
            (true, false, vec![loopback, ipv4], TAILNET_RETRY_INTERVAL),
            (true, true, vec![loopback, ipv4], TAILNET_RETRY_INTERVAL),
            (true, false, all.clone(), TAILNET_STEADY_INTERVAL),
            (true, true, all.clone(), TAILNET_FALLBACK_INTERVAL),
        ] {
            assert_eq!(
                tailnet_poll_interval(tailscale_ready, settled, &expected, |ip| bound.contains(ip)),
                interval,
                "Tailscale ready={tailscale_ready}, settled={settled}, bound={bound:?}"
            );
        }
        assert_eq!(
            tailnet_poll_interval(true, true, &HashSet::new(), |_| true),
            TAILNET_RETRY_INTERVAL
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_is_checked_against_the_current_owner() {
        struct OwnedTailnet(std::sync::Mutex<&'static str>);
        impl Tailnet for OwnedTailnet {
            fn status(&self) -> crate::tailnet::BoxFuture<'_, Result<Node>> {
                let owner = *self.0.lock().unwrap();
                Box::pin(async move {
                    if owner.is_empty() {
                        bail!("tailscaled stopped");
                    }
                    Ok(Node {
                        ips: vec!["100.64.0.1".parse().unwrap()],
                        owner: owner.into(),
                        ..Default::default()
                    })
                })
            }
            fn whois(&self, _: SocketAddr) -> crate::tailnet::BoxFuture<'_, Result<Identity>> {
                Box::pin(async {
                    Ok(Identity {
                        login: "first@example.com".into(),
                        ..Default::default()
                    })
                })
            }
        }

        let tailnet = Arc::new(OwnedTailnet(std::sync::Mutex::new("first@example.com")));
        let state = ServerState::new(AgentConfig::default(), tailnet.clone());
        state.set_node(tailnet.status().await.unwrap()).await;
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "100.64.0.1:7337".parse().unwrap());
        let peer = "100.64.0.2:40000".parse().unwrap();

        tokio::time::advance(NODE_MAX_AGE).await;
        assert!(
            state
                .authenticate(peer, &headers, false, false)
                .await
                .is_ok()
        );

        for owner in ["second@example.com", ""] {
            *tailnet.0.lock().unwrap() = owner;
            tokio::time::advance(NODE_MAX_AGE).await;
            assert!(
                state
                    .authenticate(peer, &headers, false, false)
                    .await
                    .is_err()
            );
            // `serve` must hear about it too.
            state.tailnet_changed.notified().await;
        }
    }

    #[tokio::test]
    async fn unavailable_ipv6_is_skipped_until_ipv4_is_lost() {
        for raw in ["[fd7a:115c:a1e0::1234]:7337", "[::1]:7337"] {
            let addr = raw.parse().unwrap();
            let mut unavailable = HashSet::new();
            let mut attempts = 0;
            for ipv4_ready in [true, true, false, false, true, true] {
                let listener = bind_listener(addr, ipv4_ready, &mut unavailable, async |_| {
                    attempts += 1;
                    Err(io::ErrorKind::AddrNotAvailable.into())
                })
                .await;
                assert!(listener.is_none());
                assert_eq!(unavailable.contains(&addr.ip()), ipv4_ready);
            }
            assert_eq!(attempts, 4);
        }
    }

    #[tokio::test]
    async fn transient_and_ipv4_bind_errors_are_retried() {
        for (addr, error) in [
            ("[fd7a:115c:a1e0::1234]:7337", io::ErrorKind::AddrInUse),
            ("100.102.202.1:7337", io::ErrorKind::AddrNotAvailable),
        ] {
            let addr = addr.parse().unwrap();
            let mut unavailable = HashSet::new();
            let mut attempts = 0;
            for _ in 0..2 {
                let listener = bind_listener(addr, true, &mut unavailable, async |_| {
                    attempts += 1;
                    Err(error.into())
                })
                .await;
                assert!(listener.is_none());
            }
            assert!(unavailable.is_empty());
            assert_eq!(attempts, 2);
        }
    }

    #[tokio::test]
    async fn peer_probe_connects_and_skips_offline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut peer = crate::tailnet::Peer {
            ips: vec!["127.0.0.1".parse().unwrap()],
            online: true,
            ..Default::default()
        };
        assert!(
            super::probe_peer(peer.clone(), port, Arc::new(Semaphore::new(MAX_IP_PROBES)))
                .await
                .is_some()
        );
        peer.online = false;
        assert!(
            super::probe_peer(peer.clone(), port, Arc::new(Semaphore::new(MAX_IP_PROBES)))
                .await
                .is_none()
        );
        peer.online = true;
        let closed_port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(
            super::probe_peer(peer, closed_port, Arc::new(Semaphore::new(MAX_IP_PROBES)))
                .await
                .is_none()
        );
    }
    #[test]
    fn self_host_has_stable_identity_fields_and_loopback_fallback() {
        let empty = Node::default();
        let host = self_host(&empty, 7337, false, true);
        assert_eq!(host["url"], "http://127.0.0.1:7337/");
        assert_eq!(host["online"], true);
        assert_eq!(host["os"], crate::platform::PLATFORM);
        assert!(!host["hostName"].as_str().unwrap().is_empty());

        let node = Node {
            ips: vec!["100.64.1.2".parse().unwrap()],
            dns_name: "host.tailnet.ts.net".into(),
            host_name: "host".into(),
            ..Default::default()
        };
        let host = self_host(&node, 7337, false, true);
        assert_eq!(host["url"], "http://host.tailnet.ts.net:7337/");
        assert_eq!(host["hostName"], "host");
    }

    #[tokio::test]
    async fn view_only_info_never_advertises_clipboard() {
        for (remote_input, control) in [(false, true), (true, false), (false, false)] {
            let mut config = AgentConfig::default();
            config.features.remote_input = remote_input;
            assert!(config.features.clipboard);
            let state = ServerState::new(
                config,
                Arc::new(crate::tailnet::FakeTailnet {
                    node: Node::default(),
                    identity: Identity::default(),
                }),
            );
            let info = state.info(&Identity::default(), control).await;
            assert_eq!(info["capabilities"]["clipboard"], false);
            assert_eq!(info["remoteInput"], false);
        }
    }

    #[test]
    fn host_and_origin() {
        let node = Node {
            ips: vec![
                "100.64.1.2".parse().unwrap(),
                "fd7a:115c:a1e0::1".parse().unwrap(),
            ],
            dns_name: "host.tail.ts.net".into(),
            host_name: "host".into(),
            ..Default::default()
        };
        let mut headers = HeaderMap::new();
        assert!(!valid_host(&headers, &node, false));
        for host in [
            "100.64.1.2:7337",
            "[fd7a:115c:a1e0::1]:7337",
            "host.tail.ts.net:7337",
            "host:7337",
        ] {
            headers.insert(header::HOST, host.parse().unwrap());
            headers.insert(header::ORIGIN, format!("http://{host}").parse().unwrap());
            assert!(valid_host(&headers, &node, false));
            assert!(valid_origin(&headers, false, false));
        }
        headers.insert(header::ORIGIN, "http://evil.test".parse().unwrap());
        assert!(!valid_origin(&headers, false, false));
        headers.insert(header::HOST, "evil.test:7337".parse().unwrap());
        assert!(!valid_host(&headers, &node, false));
        headers.insert(header::HOST, "127.0.0.1:7337".parse().unwrap());
        assert!(!valid_host(&headers, &node, false));
        assert!(valid_host(&headers, &node, true));
        headers.insert(header::ORIGIN, "https://127.0.0.1:7337".parse().unwrap());
        headers.insert("X-Forwarded-Proto", "https".parse().unwrap());
        assert!(valid_origin(&headers, true, false));
        assert!(!valid_origin(&headers, false, false));
        assert!(valid_origin(&headers, false, true));
        headers.insert(header::ORIGIN, "http://127.0.0.1:7337".parse().unwrap());
        assert!(valid_origin(&headers, false, true));
        assert!(!valid_origin(&headers, true, false));
        headers.insert(header::ORIGIN, "https://evil.test".parse().unwrap());
        assert!(!valid_origin(&headers, true, true));
    }

    #[tokio::test]
    async fn default_rejects_forged_loopback_header() {
        assert!(!AgentConfig::default().tailnet.serve_loopback);
        let fake = Arc::new(crate::tailnet::FakeTailnet {
            node: Node::default(),
            identity: Identity::default(),
        });
        let state = ServerState::new(AgentConfig::default(), fake);
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "localhost:7337".parse().unwrap());
        headers.insert("Tailscale-User-Login", "owner@example.com".parse().unwrap());
        let error = state
            .authenticate("127.0.0.1:12345".parse().unwrap(), &headers, false, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("loopback requires"));
    }

    #[test]
    fn media_restart_budget_aborts_stalled_runs_without_video_progress() {
        let mut budget = MediaRestartBudget::new(2, Duration::from_secs(60));

        // Even a run stalled for 65 seconds reports no successful delivery.
        // Failure detection time is deliberately not an input to the budget.
        assert!(budget.record_failure(None));
        assert!(budget.record_failure(None));
        assert!(!budget.record_failure(None));
    }

    #[test]
    fn media_restart_budget_resets_only_after_video_delivery_spans_healthy_window() {
        for (elapsed_ms, resets) in [(59_900, false), (60_000, true), (65_000, true)] {
            let mut budget = MediaRestartBudget::new(2, Duration::from_secs(60));
            assert!(budget.record_failure(None));
            assert!(budget.record_failure(None));

            let first = std::time::Instant::now();
            let last = first + Duration::from_millis(elapsed_ms);
            // A failure at 59.9 seconds may be detected by the next tick after
            // 60 seconds. Only the last completed frame determines the result.
            assert_eq!(budget.record_failure(Some((first, last))), resets);
            if resets {
                assert!(budget.record_failure(None));
                assert!(!budget.record_failure(None));
            }
        }
    }

    #[test]
    fn udp_offer_requires_explicit_enable_and_decodes_codec_list() {
        assert!(super::parse_udp_offer(Some("codecs=h264")).is_none());
        assert!(super::parse_udp_offer(Some("udp=1&codecs=")).is_none());
        let offer = super::parse_udp_offer(Some("udp=1&codecs=hevc%2Ch264&audio=0")).unwrap();
        assert_eq!(offer.codecs, ["hevc", "h264"]);
        assert!(!offer.audio);
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn udp_start_uses_computed_audio_capability_and_viewer_permissions() {
        let mut config = AgentConfig::default();
        config.tailnet.serve_loopback = true;
        config.features.remote_input = true;
        config.features.system_audio = true;
        let state = ServerState::new(
            config,
            Arc::new(crate::tailnet::FakeTailnet {
                node: Node::default(),
                identity: Identity::default(),
            }),
        );
        state.node.write().await.ips = vec!["127.0.0.1".parse().unwrap()];
        let (outgoing, _) = mpsc::channel(8);
        let (audio_output, _) = watch::channel(None);
        let session = start_udp_session(
            &state,
            false,
            &["unknown-codec".into(), "h264".into()],
            false,
            true,
            false,
            outgoing.clone(),
            &audio_output,
        )
        .await
        .unwrap();
        assert_eq!(session.video_codec(), crate::codec::VideoCodec::H264);
        assert!(
            !session.audio_available(),
            "config alone must not enable unavailable audio"
        );
        #[cfg(feature = "media")]
        assert_eq!(session.test_control_permissions(), (false, false));
        session.close().await;
        assert!(
            start_udp_session(
                &state,
                false,
                &["unknown-codec".into()],
                false,
                true,
                false,
                outgoing,
                &audio_output,
            )
            .await
            .is_err(),
            "host codec selection must reject an empty intersection"
        );
    }

    #[test]
    fn parse_audio_output_id_accepts_null_and_string_only() {
        assert_eq!(
            parse_audio_output_id(&json!({"outputId": null})),
            Some(None)
        );
        assert_eq!(
            parse_audio_output_id(&json!({"outputId": "speaker-1"})),
            Some(Some("speaker-1"))
        );
        assert_eq!(parse_audio_output_id(&json!({"outputId": 42})), None);
        assert_eq!(parse_audio_output_id(&json!({})), None);
    }

    #[tokio::test]
    async fn probe_peer_parallelizes_ipv4_and_ipv6_candidates_and_promotes_winner() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Put an unreachable IPv6 candidate first and reachable IPv4 second.
        // First-only probing fails after up to 400ms; parallel probing returns
        // immediately with the reachable IPv4 promoted to index 0.
        let unreachable_v6: IpAddr = "fd7a:115c:a1e0::dead".parse().unwrap();
        let reachable_v4: IpAddr = "127.0.0.1".parse().unwrap();
        let peer = crate::tailnet::Peer {
            host_name: "dual-stack".into(),
            ips: vec![unreachable_v6, reachable_v4],
            online: true,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let found = super::probe_peer(peer, port, Arc::new(Semaphore::new(MAX_IP_PROBES)))
            .await
            .expect("parallel probe must succeed via reachable candidate");
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "parallel probe should not wait for unreachable candidate timeout"
        );
        assert_eq!(found.ips[0], reachable_v4);
    }

    #[tokio::test]
    async fn hosts_cache_invalidates_on_tailnet_failure_and_recovers_immediately() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct FlakyTailnet {
            fail_peers: AtomicBool,
            peer_calls: AtomicUsize,
            invalidated_whois: AtomicUsize,
            peer_port: u16,
        }
        impl Tailnet for FlakyTailnet {
            fn peers(&self) -> crate::tailnet::BoxFuture<'_, Result<Vec<crate::tailnet::Peer>>> {
                self.peer_calls.fetch_add(1, Ordering::SeqCst);
                let fail = self.fail_peers.load(Ordering::SeqCst);
                let port = self.peer_port;
                Box::pin(async move {
                    let _ = port;
                    if fail {
                        anyhow::bail!("tailscaled restarting");
                    }
                    Ok(vec![crate::tailnet::Peer {
                        host_name: "peer-a".into(),
                        dns_name: "peer-a.tail.ts.net".into(),
                        ips: vec!["127.0.0.1".parse().unwrap()],
                        online: true,
                        ..Default::default()
                    }])
                })
            }
            fn status(&self) -> crate::tailnet::BoxFuture<'_, Result<Node>> {
                Box::pin(async { Ok(Node::default()) })
            }
            fn whois(&self, _: SocketAddr) -> crate::tailnet::BoxFuture<'_, Result<Identity>> {
                Box::pin(async { anyhow::bail!("whois failed") })
            }
            fn invalidate_whois(&self, _: IpAddr) -> crate::tailnet::BoxFuture<'_, ()> {
                self.invalidated_whois.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {})
            }
        }

        let peer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_port = peer_listener.local_addr().unwrap().port();
        let tailnet = Arc::new(FlakyTailnet {
            fail_peers: AtomicBool::new(true),
            peer_calls: AtomicUsize::new(0),
            invalidated_whois: AtomicUsize::new(0),
            peer_port,
        });
        let mut config = AgentConfig::default();
        config.tailnet.port = peer_port;
        config.tailnet.serve_loopback = true;
        config.tailnet.discover_peers = true;
        let state = ServerState::new(config, tailnet.clone());
        state.node.write().await.owner = "owner@example.com".into();

        // Pre-populate stale peer cache; a whois failure must invalidate it.
        state.hosts.lock().await.peers = Some((std::time::Instant::now(), Vec::new()));
        let mut ts_headers = HeaderMap::new();
        ts_headers.insert(header::HOST, "100.64.0.1:7337".parse().unwrap());
        assert!(
            state
                .authenticate(
                    "100.64.0.2:40000".parse().unwrap(),
                    &ts_headers,
                    false,
                    false
                )
                .await
                .is_err()
        );
        assert_eq!(tailnet.invalidated_whois.load(Ordering::SeqCst), 1);
        assert!(state.hosts.lock().await.peers.is_none());

        // Failed /v1/hosts discovery must NOT cache an empty list for 15s.
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:7337".parse().unwrap());
        headers.insert("Tailscale-User-Login", "owner@example.com".parse().unwrap());
        let resp = super::hosts(
            State(state.clone()),
            ConnectInfo("127.0.0.1:50000".parse().unwrap()),
            Extension(false),
            headers.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.hosts.lock().await.peers.is_none());

        // Immediately recovering Tailscale must populate peers on the next call.
        tailnet.fail_peers.store(false, Ordering::SeqCst);
        let resp = super::hosts(
            State(state.clone()),
            ConnectInfo("127.0.0.1:50001".parse().unwrap()),
            Extension(false),
            headers,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(tailnet.peer_calls.load(Ordering::SeqCst), 2);
        let cached = state.hosts.lock().await;
        assert_eq!(cached.peers.as_ref().unwrap().1.len(), 1);
        assert_eq!(cached.peers.as_ref().unwrap().1[0].host_name, "peer-a");
    }

    #[cfg(feature = "web-viewer")]
    #[tokio::test]
    async fn viewer_lab_gates_assets_and_upgrade_before_starting_a_session() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for enabled in [false, true] {
            let mut config = AgentConfig::default();
            config.tailnet.serve_loopback = true;
            let mut state = ServerState::new(
                config,
                Arc::new(crate::tailnet::FakeTailnet {
                    node: Node::default(),
                    identity: Identity::default(),
                }),
            );
            assert!(!state.web_viewer);
            Arc::get_mut(&mut state).unwrap().web_viewer = enabled;
            state.node.write().await.owner = "owner@example.com".into();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = router(state.clone(), true);
            let task = tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });
            for (path, expected) in [
                ("/", 200),
                ("/viewer", 200),
                ("/viewer.js", 200),
                ("/audio.js", 200),
                ("/controls.js", 200),
                ("/fec.js", 200),
                ("/controllers.js", 200),
                ("/dualsense.js", 200),
                ("/recorder.js", 200),
                ("/v1/connect?web=1", 400),
            ] {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let request = format!(
                    "GET {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://{addr}\r\nTailscale-User-Login: owner@example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 13\r\n\r\n"
                );
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut status = String::new();
                BufReader::new(stream).read_line(&mut status).await.unwrap();
                let code = if enabled { expected } else { 404 };
                assert!(
                    status.starts_with(&format!("HTTP/1.1 {code} ")),
                    "{path}: {status}"
                );
            }
            assert!(state.active.lock().await.is_none());
            task.abort();
        }
    }

    #[cfg(feature = "udp")]
    #[tokio::test]
    async fn websocket_resume_migrates_control_without_tearing_down_udp_session() {
        use crate::udp_transport::{PacketKind, decode_packet};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn receive_reply(
            socket: &tokio::net::UdpSocket,
            host: SocketAddr,
            token: u64,
            expected: PacketKind,
        ) -> Vec<u8> {
            // The socket also carries video. Keep a single deadline across
            // datagrams and ignore traffic left over from earlier sessions.
            let mut buf = [0_u8; 2048];
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let (n, source) = socket.recv_from(&mut buf).await.unwrap();
                    let (header, payload) = decode_packet(&buf[..n]).unwrap();
                    if source == host && header.kind == expected {
                        assert_eq!(header.token, token);
                        return payload.to_vec();
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {expected:?} from {host}"))
        }

        async fn ws_connect(addr: SocketAddr, path: &str) -> tokio::net::TcpStream {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET {path} HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Origin: http://127.0.0.1:{port}\r\n\
                 Tailscale-User-Login: owner@example.com\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n",
                port = addr.port()
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            let mut byte = [0_u8; 1];
            while !resp.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                resp.push(byte[0]);
            }
            let header_text = String::from_utf8_lossy(&resp);
            assert!(
                header_text.starts_with("HTTP/1.1 101"),
                "expected 101 upgrade, got: {header_text}"
            );
            stream
        }

        async fn ws_send_text(stream: &mut tokio::net::TcpStream, text: &str) {
            let payload = text.as_bytes();
            let mask = [0x12, 0x34, 0x56, 0x78];
            let mut frame = Vec::with_capacity(payload.len() + 14);
            frame.push(0x81);
            if payload.len() < 126 {
                frame.push(0x80 | payload.len() as u8);
            } else {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i % 4]);
            }
            stream.write_all(&frame).await.unwrap();
        }

        async fn ws_recv_json(stream: &mut tokio::net::TcpStream) -> Value {
            let mut hdr = [0_u8; 2];
            stream.read_exact(&mut hdr).await.unwrap();
            let len_tag = (hdr[1] & 0x7f) as usize;
            let len = if len_tag == 126 {
                let mut ext = [0_u8; 2];
                stream.read_exact(&mut ext).await.unwrap();
                u16::from_be_bytes(ext) as usize
            } else if len_tag == 127 {
                let mut ext = [0_u8; 8];
                stream.read_exact(&mut ext).await.unwrap();
                u64::from_be_bytes(ext) as usize
            } else {
                len_tag
            };
            let mut payload = vec![0_u8; len];
            stream.read_exact(&mut payload).await.unwrap();
            serde_json::from_slice(&payload).unwrap()
        }

        let mut config = AgentConfig::default();
        config.tailnet.serve_loopback = true;
        config.features.remote_input = false;
        config.features.system_audio = false;
        let fake = Arc::new(crate::tailnet::FakeTailnet {
            node: Node {
                ips: vec!["127.0.0.1".parse().unwrap()],
                owner: "owner@example.com".into(),
                ..Default::default()
            },
            identity: Identity {
                login: "owner@example.com".into(),
                ..Default::default()
            },
        });
        let state = ServerState::new(config, fake);
        state.node.write().await.owner = "owner@example.com".into();
        state.node.write().await.ips = vec!["127.0.0.1".parse().unwrap()];

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(state.clone(), false);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        // 1. Initial connection + udp-start. Native desktop clients pipeline
        // udp-start behind the WebSocket handshake so host capability work does not
        // serialize another signaling RTT; the ordered stream must still yield hello first.
        let mut ws1 = ws_connect(addr, "/v1/connect?maxFps=30&maxBitrateKbps=500").await;
        ws_send_text(
            &mut ws1,
            r#"{"type":"udp-start","codecs":["h264"],"audio":true}"#,
        )
        .await;
        let hello = ws_recv_json(&mut ws1).await;
        assert_eq!(hello["type"], "hello");
        let ready = ws_recv_json(&mut ws1).await;
        assert_eq!(ready["type"], "udp-ready");
        assert_eq!(
            ready["audio"], false,
            "host capability gates pipelined audio"
        );
        #[cfg(feature = "media")]
        {
            tokio::time::timeout(Duration::from_secs(5), async {
                while state.media_start_limits.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("media spawned with initial limits");
            let initial = state.media_start_limits.lock().unwrap()[0];
            assert_eq!(initial.max_fps, Some(30));
            assert_eq!(initial.max_bitrate_kbps, Some(500));
        }
        // Older viewers disconnect on unknown messages, so the recording state
        // is only sent after a viewer asks for it.
        assert_eq!(hello["host"]["capabilities"]["liveRecording"], true);
        assert_eq!(hello["host"]["capabilities"]["labs"], json!([]));
        ws_send_text(&mut ws1, r#"{"type":"recording"}"#).await;
        let recording = tokio::time::timeout(Duration::from_secs(3), ws_recv_json(&mut ws1))
            .await
            .unwrap();
        assert_eq!(recording["type"], "recording");
        assert_eq!(recording["enabled"], false);
        assert_eq!(hello["host"]["capabilities"]["route"], true);
        assert_eq!(hello["host"]["capabilities"]["directConnection"], true);
        for (body, status, reply) in [
            ("", "200", "epochMs"),
            ("{\"recording\":1,\"offset_ms\":-5}\n", "400", "not open"),
            ("not json\n", "400", ""),
        ] {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "POST /v1/diagnostics/client-log HTTP/1.1\r\n\
                 Host: 127.0.0.1:{}\r\n\
                 Tailscale-User-Login: owner@example.com\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                addr.port(),
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")) && response.contains(reply),
                "{response}"
            );
        }
        // Another login must not be able to copy recordings.
        for (path, login, status) in [
            ("", "owner@example.com", "200"),
            ("/1/0", "owner@example.com", "404"),
            ("", "stranger@example.com", "403"),
            ("/1/0", "stranger@example.com", "403"),
        ] {
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let request = format!(
                "GET /v1/diagnostics/recordings{path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\
                 Tailscale-User-Login: {login}\r\nConnection: close\r\n\r\n",
                addr.port(),
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{path}: {response}"
            );
        }
        let port = ready["port"].as_u64().unwrap() as u16;
        let token_hex = ready["token"].as_str().unwrap().to_owned();
        let token = u64::from_str_radix(&token_hex, 16).unwrap();

        // Establish UDP session with HELLO -> HELLO_ACK.
        let udp_host = SocketAddr::new("127.0.0.1".parse().unwrap(), port);
        let udp_client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        udp_client
            .send_to(
                &crate::udp_transport::encode_packet(
                    crate::udp_transport::PacketKind::Hello,
                    0,
                    token,
                    &[],
                ),
                udp_host,
            )
            .await
            .unwrap();
        receive_reply(&udp_client, udp_host, token, PacketKind::HelloAck).await;

        ws_send_text(&mut ws1, r#"{"type":"route"}"#).await;
        let route = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let message = ws_recv_json(&mut ws1).await;
                if message["type"] == "route" {
                    break message;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(route, json!({"type": "route", "route": "local"}));

        // 2. Drop the first WebSocket (simulating Wi-Fi -> 5G TCP break).
        drop(ws1);

        // 3. Reconnect with ?resume=<token> and verify seamless udp-resumed.
        let mut ws2 = ws_connect(addr, &format!("/v1/connect?resume={token_hex}")).await;
        let resumed = tokio::time::timeout(Duration::from_secs(5), ws_recv_json(&mut ws2))
            .await
            .expect("udp-resumed");
        assert_eq!(resumed["type"], "udp-resumed");
        assert_eq!(resumed["port"].as_u64().unwrap() as u16, port);
        assert_eq!(resumed["token"].as_str().unwrap(), token_hex);

        // 4. Verify the existing UDP session is still alive on the exact same port/token.
        udp_client
            .send_to(
                &crate::udp_transport::encode_packet(
                    crate::udp_transport::PacketKind::Ping,
                    0,
                    token,
                    &42_u64.to_le_bytes(),
                ),
                udp_host,
            )
            .await
            .unwrap();
        let pong = receive_reply(&udp_client, udp_host, token, PacketKind::Pong).await;
        assert_eq!(pong, 42_u64.to_le_bytes());

        // 5. Wrong resume token falls back to a fresh hello session.
        let mut ws3 = ws_connect(addr, "/v1/connect?resume=0000000000000000").await;
        let fresh = tokio::time::timeout(Duration::from_secs(5), ws_recv_json(&mut ws3))
            .await
            .expect("fresh hello on mismatched resume token");
        assert_eq!(fresh["type"], "hello");
        assert!(fresh.get("udp").is_none());

        // 6. A client that did not receive a prestarted offer still uses explicit udp-start.
        ws_send_text(
            &mut ws3,
            r#"{"type":"udp-start","codecs":["h264"],"audio":false}"#,
        )
        .await;
        let explicit = tokio::time::timeout(Duration::from_secs(5), ws_recv_json(&mut ws3))
            .await
            .expect("explicit udp-ready fallback");
        assert_eq!(explicit["type"], "udp-ready");
        assert_eq!(explicit["codec"], "h264");

        // 7. A prestart offer is embedded in hello after authentication, and a
        // client that disconnects before UDP Hello cancels without capture startup.
        let starts_before = state.udp_starts.load(std::sync::atomic::Ordering::Relaxed);
        let mut ws4 = ws_connect(
            addr,
            "/v1/connect?udp=1&codecs=h264&audio=1&maxFps=30&maxBitrateKbps=500",
        )
        .await;
        // Match the desktop's eager compatibility start while hello is pending.
        ws_send_text(
            &mut ws4,
            r#"{"type":"udp-start","codecs":["h264"],"audio":true,"maxFps":30,"maxBitrateKbps":500}"#,
        )
        .await;
        let offered = tokio::time::timeout(Duration::from_secs(5), ws_recv_json(&mut ws4))
            .await
            .expect("prestart hello");
        assert_eq!(offered["type"], "hello");
        assert_eq!(offered["udp"]["type"], "udp-ready");
        assert_eq!(offered["udp"]["codec"], "h264");
        assert_eq!(offered["udp"]["audio"], false);
        {
            let observed = state.udp_observation.lock().unwrap();
            let limits = *observed.as_ref().unwrap().limits.borrow();
            assert_eq!(limits.max_fps, Some(30), "query caps seed before UDP Hello");
            assert_eq!(limits.max_bitrate_kbps, Some(500));
        }
        let duplicate = ws_recv_json(&mut ws4).await;
        assert_eq!(
            duplicate, offered["udp"],
            "compatibility start reuses owned port/token/codec/audio"
        );
        assert_eq!(
            state.udp_starts.load(std::sync::atomic::Ordering::Relaxed),
            starts_before + 1
        );
        #[cfg(feature = "media")]
        let media_before = state
            .media_starts
            .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "media")]
        {
            let observed = state.udp_observation.lock().unwrap();
            assert_eq!(*observed.as_ref().unwrap().keyframes.borrow(), 0);
        }
        // Later duplicate offers cannot reset quality or renegotiate codecs.
        #[cfg(feature = "media")]
        let (connected_media_starts, connected_keyframes) = {
            let udp_target = SocketAddr::new(
                "127.0.0.1".parse().unwrap(),
                offered["udp"]["port"].as_u64().unwrap() as u16,
            );
            let prestart_token =
                u64::from_str_radix(offered["udp"]["token"].as_str().unwrap(), 16).unwrap();
            udp_client
                .send_to(
                    &crate::udp_transport::encode_packet(
                        crate::udp_transport::PacketKind::Hello,
                        0,
                        prestart_token,
                        &[],
                    ),
                    udp_target,
                )
                .await
                .unwrap();
            receive_reply(
                &udp_client,
                udp_target,
                prestart_token,
                PacketKind::HelloAck,
            )
            .await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while state
                    .media_starts
                    .load(std::sync::atomic::Ordering::Relaxed)
                    == media_before
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("one media spawn after Connected");
            let starts = state
                .media_starts
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(starts, media_before + 1);
            let observed = state.udp_observation.lock().unwrap();
            (starts, *observed.as_ref().unwrap().keyframes.borrow())
        };
        #[cfg(feature = "media")]
        {
            let starts = state.media_start_limits.lock().unwrap();
            assert_eq!(
                starts.last().unwrap().max_fps,
                Some(30),
                "media sees the first query caps"
            );
            assert_eq!(starts.last().unwrap().max_bitrate_kbps, Some(500));
        }
        ws_send_text(&mut ws4, r#"{"type":"udp-control","text":"{\"type\":\"quality\",\"maxFps\":20,\"maxBitrateKbps\":600}"}"#).await;
        ws_send_text(
            &mut ws4,
            r#"{"type":"udp-start","codecs":["unknown-codec"],"audio":false,"maxFps":60,"maxBitrateKbps":2000}"#,
        )
        .await;
        assert_eq!(ws_recv_json(&mut ws4).await, offered["udp"]);
        #[cfg(feature = "media")]
        {
            let observed = state.udp_observation.lock().unwrap();
            let observed = observed.as_ref().unwrap();
            assert_eq!(
                *observed.keyframes.borrow(),
                connected_keyframes,
                "duplicates must not request IDR"
            );
            assert_eq!(observed.limits.borrow().max_fps, Some(20));
            assert_eq!(observed.limits.borrow().max_bitrate_kbps, Some(600));
            assert_eq!(
                state
                    .media_starts
                    .load(std::sync::atomic::Ordering::Relaxed),
                connected_media_starts,
                "duplicate start must not spawn a second media pipeline"
            );
        }
        // A successful authenticated resume ignores a new query offer too.
        // Its old configured caps can differ from live post-connect quality.
        let limits_before_resume = *state
            .udp_observation
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .limits
            .borrow();
        let mut resumed_ws = ws_connect(addr, &format!(
            "/v1/connect?resume={}&udp=1&codecs=unknown-codec&audio=0&maxFps=120&maxBitrateKbps=2000",
            offered["udp"]["token"].as_str().unwrap(),
        )).await;
        let resumed_prestart = ws_recv_json(&mut resumed_ws).await;
        let mut expected_resume = offered["udp"].clone();
        expected_resume["type"] = json!("udp-resumed");
        assert_eq!(resumed_prestart, expected_resume);
        assert_eq!(
            *state
                .udp_observation
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .limits
                .borrow(),
            limits_before_resume,
            "resume query must not seed or reset an existing session"
        );
        assert_eq!(
            state.udp_starts.load(std::sync::atomic::Ordering::Relaxed),
            starts_before + 1
        );
        #[cfg(feature = "media")]
        {
            assert_eq!(
                state
                    .media_starts
                    .load(std::sync::atomic::Ordering::Relaxed),
                connected_media_starts
            );
            assert_eq!(
                *state
                    .udp_observation
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .keyframes
                    .borrow(),
                connected_keyframes
            );
        }
        ws4 = resumed_ws;
        // Explicit cancellation tears down the owned prestarted session.
        ws_send_text(&mut ws4, r#"{"type":"end"}"#).await;
        let ended = ws_recv_json(&mut ws4).await;
        assert_eq!(ended["type"], "end");
        assert_eq!(
            state.udp_starts.load(std::sync::atomic::Ordering::Relaxed),
            starts_before + 1
        );
        drop(ws4);
        let mut ws5 = ws_connect(addr, "/v1/connect?udp=1&codecs=h264&audio=0").await;
        let cancelled = ws_recv_json(&mut ws5).await;
        assert!(cancelled["udp"]["token"].is_string());
        #[cfg(feature = "media")]
        let cancelled_media_starts = state
            .media_starts
            .load(std::sync::atomic::Ordering::Relaxed);
        ws_send_text(&mut ws5, r#"{"type":"end"}"#).await;
        assert_eq!(ws_recv_json(&mut ws5).await["type"], "end");
        #[cfg(feature = "media")]
        assert_eq!(
            state
                .media_starts
                .load(std::sync::atomic::Ordering::Relaxed),
            cancelled_media_starts,
            "cancellation before UDP Hello must not spawn media"
        );
        drop(ws5);

        state.stop().await;
        server_task.abort();
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn low_latency_tcp_acceptor_sets_nodelay_dscp_af41_and_macos_responsive_data() {
        use axum_server::accept::Accept;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let client_task = tokio::spawn(async move { tokio::net::TcpStream::connect(addr).await });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_task.await.unwrap().unwrap();
        let (accepted, ()) = LowLatencyTcpAcceptor
            .accept(server_stream, ())
            .await
            .unwrap();
        assert!(accepted.nodelay().unwrap());
        assert_eq!(
            socket2::SockRef::from(&accepted).tos_v4().unwrap(),
            CONTROL_TCP_DSCP_AF41_TOS
        );
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
            const NET_SERVICE_TYPE_RD: libc::c_int = 8;
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    accepted.as_raw_fd(),
                    libc::SOL_SOCKET,
                    SO_NET_SERVICE_TYPE,
                    (&raw mut val).cast::<libc::c_void>(),
                    &raw mut len,
                )
            };
            assert_eq!(rc, 0);
            assert_eq!(val, NET_SERVICE_TYPE_RD);
        }
    }
}
