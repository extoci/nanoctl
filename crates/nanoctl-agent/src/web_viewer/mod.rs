//! One authenticated browser session. Each path is a temporary UDP peer of
//! the existing encoder. Only a real session Hello may move video to a path.
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::http::HeaderValue;
use bytes::Bytes;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{sync::mpsc, time::timeout};
use web_transport_quinn::{Request, Session};

use crate::{
    labs,
    tailnet::{Route, Tailnet},
    udp_transport::{PacketKind, UDP_HEADER_LEN, UDP_VIDEO_CHUNK, decode_packet},
};

pub(crate) struct Viewer {
    pub bind_ip: IpAddr,
    pub peer: IpAddr,
    pub origin: HeaderValue,
}

impl Viewer {
    pub async fn run(
        self,
        target: SocketAddr,
        tailnet: Arc<dyn Tailnet>,
        outgoing: mpsc::Sender<Value>,
    ) -> Result<()> {
        let socket = UdpSocket::bind((self.bind_ip, 0))?;
        let local = socket.local_addr()?;
        let baseline = self.connect(socket, local, false, &outgoing).await?;
        // Never delay the first frame for route discovery. The baseline stays
        // connected during probes and after a successful switch.
        let direct = async {
            if !labs::active().contains(labs::DIRECT_CONNECTION) || self.peer.is_loopback() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            if !matches!(tailnet.route(self.peer).await, Some(Route::Relay(_))) {
                return Ok(());
            }
            let (socket, address) = crate::direct::web_endpoint().await?;
            let session = self.connect(socket, address, true, &outgoing).await?;
            bridge(session, target).await
        };
        let baseline = bridge(baseline, target);
        tokio::pin!(baseline);
        tokio::select! {
            result = &mut baseline => result,
            result = direct => {
                if let Err(error) = result {
                    tracing::debug!(%error, "Direct browser path unavailable");
                }
                baseline.await
            }
        }
    }

    async fn connect(
        &self,
        socket: UdpSocket,
        address: SocketAddr,
        direct: bool,
        outgoing: &mpsc::Sender<Value>,
    ) -> Result<Session> {
        // The WebSocket supplies both a single-use capability and the pin for
        // this short-lived certificate, including when dialing a public IP.
        let mut params = rcgen::CertificateParams::new(vec![address.ip().to_string()])?;
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
        params.not_after = params.not_before + time::Duration::days(2);
        let key = rcgen::KeyPair::generate()?;
        let cert = params.self_signed(&key)?;
        let hash = Sha256::digest(cert.der()).to_vec();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )?;
        tls.alpn_protocols = vec![web_transport_quinn::ALPN.as_bytes().to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        // Leave room for QUIC around a complete 1187-byte video datagram
        // inside Tailscale's 1280-byte MTU. Bound stale video under loss.
        transport
            .initial_mtu(if address.is_ipv6() { 1232 } else { 1250 })
            .datagram_send_buffer_size(128 * 1024)
            .datagram_receive_buffer_size(Some(64 * 1024))
            .max_concurrent_bidi_streams(1u8.into())
            .max_concurrent_uni_streams(3u8.into());
        config
            .transport_config(Arc::new(transport))
            .migration(false);
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config),
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        let path = format!("/{}", uuid::Uuid::new_v4());
        outgoing
            .send(json!({
                "type": "web-path", "direct": direct, "hash": hash,
                "url": format!("https://{address}{path}"),
            }))
            .await?;

        // Only one handshake at a time, with an absolute deadline for the
        // listener. Reject other tailnet devices before doing any TLS work.
        let session = timeout(Duration::from_secs(8), async {
            while let Some(incoming) = endpoint.accept().await {
                if !direct && incoming.remote_address().ip() != self.peer {
                    incoming.refuse();
                    continue;
                }
                if !incoming.remote_address_validated() && incoming.may_retry() {
                    let _ = incoming.retry();
                    continue;
                }
                let handshake = async {
                    let request = Request::accept(incoming.await?).await?;
                    ensure!(
                        request.url.path() == path
                            && request.headers.get("origin") == Some(&self.origin),
                        "unrecognized browser"
                    );
                    Ok::<_, anyhow::Error>(request.ok().await?)
                };
                if let Ok(Ok(session)) = timeout(Duration::from_secs(3), handshake).await {
                    return Some(session);
                }
            }
            None
        })
        .await?
        .context("WebTransport listener stopped")?;
        endpoint.set_server_config(None);
        ensure!(
            session.max_datagram_size() >= UDP_HEADER_LEN + 17 + UDP_VIDEO_CHUNK,
            "WebTransport datagram limit too small"
        );
        Ok(session)
    }
}

async fn bridge(session: Session, target: SocketAddr) -> Result<()> {
    let peer = tokio::net::UdpSocket::bind((target.ip(), 0)).await?;
    peer.connect(target).await?;
    let mut buffer = [0; 2048];
    let mut started = false;
    loop {
        tokio::select! {
            data = session.read_datagram() => {
                let data = data?;
                // Nine-byte probe echoes stay outside the UDP session so they
                // cannot steal the stream from the current viewer address.
                if data.len() == 9 && data[0] == 0 {
                    session.send_datagram(data)?;
                } else if let Some((header, _)) = decode_packet(&data) {
                    started |= header.kind == PacketKind::Hello;
                    if started {
                        peer.send(&data).await?;
                    }
                }
            }
            len = peer.recv(&mut buffer) => {
                session.send_datagram(Bytes::copy_from_slice(&buffer[..len?]))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udp_transport::encode_packet;
    use web_transport_quinn::{ClientBuilder, proto::ConnectRequest};

    #[tokio::test]
    async fn pinned_path_rejects_other_origins_and_probes_do_not_move_video() -> Result<()> {
        let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        let address = socket.local_addr()?;
        let origin = HeaderValue::from_static("https://pc.example:7337");
        let viewer = Viewer {
            bind_ip: address.ip(),
            peer: address.ip(),
            origin: origin.clone(),
        };
        let (tx, mut rx) = mpsc::channel(1);
        let host = async {
            let session = viewer.connect(socket, address, true, &tx).await?;
            bridge(session, target.local_addr()?).await
        };
        let browser = async {
            let offer = rx.recv().await.unwrap();
            let client = ClientBuilder::new().with_server_certificate_hashes(vec![
                serde_json::from_value(offer["hash"].clone())?,
            ])?;
            let url = reqwest::Url::parse(offer["url"].as_str().unwrap())?;
            let request = |origin| {
                ConnectRequest::new(url.clone()).with_header(axum::http::header::ORIGIN, origin)
            };
            assert!(
                client
                    .connect(request(HeaderValue::from_static("https://other.example")))
                    .await
                    .is_err()
            );
            let session = client.connect(request(origin)).await?;
            let probe = Bytes::from_static(&[0; 9]);
            session.send_datagram(probe.clone())?;
            assert_eq!(session.read_datagram().await?, probe);
            let hello = Bytes::from(encode_packet(PacketKind::Hello, 0, 123, &[]));
            session.send_datagram(hello.clone())?;
            let mut buffer = [0; 2048];
            let (len, from) = target.recv_from(&mut buffer).await?;
            assert_eq!(&buffer[..len], hello.as_ref());
            let video = encode_packet(PacketKind::Video, 1, 123, &[0xab; UDP_VIDEO_CHUNK + 17]);
            target.send_to(&video, from).await?;
            assert_eq!(session.read_datagram().await?, video);
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = host => result,
            result = timeout(Duration::from_secs(8), browser) => result?,
        }
    }
}
