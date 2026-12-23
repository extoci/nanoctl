use super::*;
use crate::udp_transport::{PacketKind, UdpHostSession, decode_packet, encode_packet};
use base64::Engine as _;

fn v4(text: &str) -> SocketAddrV4 {
    text.parse().unwrap()
}

/// `apps/ios/Tests/DirectPathTests.swift` checks the same bytes.
#[test]
fn packets_match_the_phone_format() {
    let key: Vec<u8> = (0..32).collect();
    let mut sealer = Sealer::new(&key).unwrap();
    let mut packet = Vec::new();
    sealer.seal(KIND_SESSION, b"nanoctl", &mut packet);
    let hex: String = packet.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hex, VECTOR);
    let mut opener = Opener::new(&key).unwrap();
    let opened = opener.open(&mut packet).unwrap();
    assert_eq!(
        (opened.kind, opened.payload),
        (KIND_SESSION, &b"nanoctl"[..])
    );
}

const VECTOR: &str = "d1000000000000000117b8de922b974472161b9d97723e2de992a536a9b9e3a434";

#[test]
fn forged_changed_and_repeated_packets_are_ignored() {
    let mut sealer = Sealer::new(&[7; 32]).unwrap();
    let mut opener = Opener::new(&[7; 32]).unwrap();
    let mut packet = Vec::new();
    sealer.seal(KIND_SESSION, b"key down", &mut packet);
    for at in 0..packet.len() {
        let mut changed = packet.clone();
        changed[at] ^= 1;
        assert!(opener.open(&mut changed).is_none(), "byte {at}");
    }
    for len in 0..packet.len() {
        assert!(opener.open(&mut packet[..len].to_vec()).is_none());
    }
    assert!(
        Opener::new(&[8; 32])
            .unwrap()
            .open(&mut packet.clone())
            .is_none()
    );
    assert!(opener.open(&mut packet.clone()).is_some());
    assert!(opener.open(&mut packet).is_none(), "replayed");
}

#[test]
fn replay_filter_allows_reordering_inside_its_window() {
    let mut filter = ReplayFilter {
        newest: 0,
        seen: [0; (REPLAY_WINDOW / 64) as usize],
    };
    for counter in [1, 5, 3, 2_000, 4, 2_051] {
        assert!(filter.is_fresh(counter), "{counter}");
        filter.accept(counter);
        assert!(!filter.is_fresh(counter), "{counter} again");
    }
    assert!(!filter.is_fresh(3), "older than the window");
    assert!(filter.is_fresh(6), "inside the window and never seen");
    filter.accept(1_000_000);
    assert!(!filter.is_fresh(2_051));
    assert!(filter.is_fresh(999_999));
}

#[test]
fn stun_answers_are_parsed_and_bad_ones_ignored() {
    let id = *b"abcdefghijkl";
    let mut packet = vec![1, 1, 0, 20];
    packet.extend(STUN_COOKIE.to_be_bytes());
    packet.extend(id);
    // An unknown attribute with padding comes first.
    packet.extend([0x80, 0x22, 0, 3, b'a', b'b', b'c', 0]);
    packet.extend([0, 0x20, 0, 8, 0, 1]);
    packet.extend((42_199_u16 ^ 0x2112).to_be_bytes());
    packet.extend((u32::from(Ipv4Addr::new(203, 0, 113, 9)) ^ STUN_COOKIE).to_be_bytes());
    assert_eq!(parse_stun(&packet), Some((id, v4("203.0.113.9:42199"))));
    for len in 0..packet.len() {
        assert_eq!(parse_stun(&packet[..len]), None, "{len}");
    }
}

#[test]
fn port_search_covers_a_nearby_mobile_port() {
    // The ports of a real 5G run. The carrier then used 42199.
    let seen =
        [42216, 42214, 42211, 42212].map(|port| SocketAddrV4::new([1, 2, 3, 4].into(), port));
    let plan = knock_plan(&seen, false);
    let tries = plan.iter().position(|to| to.port() == 42199).unwrap();
    assert!(tries < 40, "{tries}");
    assert!(plan.len() <= KNOCK_PORTS);

    // A phone on Wi-Fi keeps its port. There is nothing to search.
    let fixed = [v4("1.2.3.4:59057"); 2];
    assert_eq!(knock_plan(&fixed, false), [v4("1.2.3.4:59057")]);
    // Every try would open another mapping on this host's router.
    assert_eq!(knock_plan(&seen, true).len(), 4);
    // Ports near the end of the range must not wrap.
    assert!(
        knock_plan(&[v4("1.2.3.4:65530")], false)
            .iter()
            .all(|to| to.port() > 65_000)
    );
    assert!(knock_plan(&[], false).is_empty());
}

#[test]
fn viewer_addresses_are_limited_to_public_ones() {
    let mut list = vec![
        "1.2.3.4:0",
        "192.168.1.1:9",
        "127.0.0.1:9",
        "100.64.0.1:9",
        "x",
        "8.8.8.8:5",
    ];
    let message = |list: &[&str]| json!({ "addresses": list });
    assert_eq!(
        parse_viewer_addresses(&message(&list), false),
        [v4("8.8.8.8:5")]
    );
    list = vec!["8.8.8.8:5"; 100];
    assert_eq!(
        parse_viewer_addresses(&message(&list), false).len(),
        MAX_VIEWER_ADDRESSES
    );
    let many: Vec<_> = (1..9)
        .map(|at| SocketAddrV4::new([9, 9, 9, at].into(), 5000))
        .collect();
    let mut ips: Vec<_> = knock_plan(&many, false).iter().map(|to| *to.ip()).collect();
    ips.sort_unstable();
    ips.dedup();
    assert_eq!(ips.len(), MAX_VIEWER_IPS);
}

/// Answers like a public server, or like one behind a network that changes the
/// port for each destination when `shift` is not zero.
async fn stun_server(shift: u16) -> (&'static [&'static str], tokio::task::JoinHandle<()>) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let name: &'static str = Box::leak(socket.local_addr().unwrap().to_string().into_boxed_str());
    let task = tokio::spawn(async move {
        let mut buf = [0; 100];
        while let Ok((_, from)) = socket.recv_from(&mut buf).await {
            let mut packet = vec![1, 1, 0, 12];
            packet.extend_from_slice(&buf[4..20]);
            packet.extend([0, 0x20, 0, 8, 0, 1]);
            packet.extend(((from.port() + shift) ^ 0x2112).to_be_bytes());
            packet.extend((u32::from(Ipv4Addr::LOCALHOST) ^ STUN_COOKIE).to_be_bytes());
            socket.send_to(&packet, from).await.unwrap();
        }
    });
    (vec![name].leak(), task)
}

struct Phone {
    socket: UdpSocket,
    sealer: Sealer,
    opener: Opener,
    host: SocketAddr,
}

impl Phone {
    fn new(socket: UdpSocket, answer: &Value) -> Self {
        let keys = base64::engine::general_purpose::STANDARD
            .decode(answer["key"].as_str().unwrap())
            .unwrap();
        Self {
            socket,
            opener: Opener::new(&keys[..KEY]).unwrap(),
            sealer: Sealer::new(&keys[KEY..]).unwrap(),
            host: answer["addresses"][0].as_str().unwrap().parse().unwrap(),
        }
    }

    async fn send(&mut self, kind: u8, payload: &[u8]) {
        let mut packet = Vec::new();
        self.sealer.seal(kind, payload, &mut packet);
        self.socket.send_to(&packet, self.host).await.unwrap();
    }

    async fn receive(&mut self, kind: u8) -> Vec<u8> {
        let mut buf = [0; 2048];
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (len, _) = self.socket.recv_from(&mut buf).await.unwrap();
                if let Some(packet) = self.opener.open(&mut buf[..len])
                    && packet.kind == kind
                {
                    return packet.payload.to_vec();
                }
            }
        })
        .await
        .expect("no packet from the host")
    }
}

async fn host_session(outgoing: mpsc::Sender<Value>) -> (UdpHostSession, SocketAddr, u64) {
    let session = UdpHostSession::start(
        "127.0.0.1".parse().unwrap(),
        &["h264".to_owned()],
        false,
        false,
        false,
        None,
        outgoing,
    )
    .await
    .unwrap();
    let address = SocketAddr::new(session.bind_ip(), session.port());
    let token = u64::from_str_radix(&session.token_hex(), 16).unwrap();
    (session, address, token)
}

/// The port search can also knock on a test socket with a nearby port.
async fn session_reply(socket: &UdpSocket) {
    let mut buf = [0; 2048];
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (len, _) = socket.recv_from(&mut buf).await.unwrap();
            if decode_packet(&buf[..len]).is_some() {
                return;
            }
        }
    })
    .await
    .expect("no session reply");
}

/// The phone's real port is one neither side has seen, and its network drops
/// everything until the host happens to knock on it.
#[tokio::test]
async fn an_unseen_port_is_found_and_the_session_moves_without_flapping_back() {
    let (outgoing, mut messages) = mpsc::channel(8);
    let (session, address, token) = host_session(outgoing.clone()).await;
    let (stun, server) = stun_server(0).await;

    // The session starts on the slow path.
    let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hello = encode_packet(PacketKind::Hello, 0, token, &[]);
    relay.send_to(&hello, address).await.unwrap();
    session_reply(&relay).await;

    let start = json!({"type":"direct-start","id":4});
    let direct =
        DirectPath::start_with(&start, address, async { true }, outgoing, stun, &[]).unwrap();
    let answer = messages.recv().await.unwrap();
    assert_eq!(
        (&answer["type"], &answer["id"]),
        (&json!("direct-answer"), &json!(4))
    );
    let mut phone = Phone::new(UdpSocket::bind("127.0.0.1:0").await.unwrap(), &answer);
    let port = phone.socket.local_addr().unwrap().port();
    let near = if port > 60_000 { port - 100 } else { port + 12 };
    let seen = [
        format!("127.0.0.1:{near}"),
        relay.local_addr().unwrap().to_string(),
    ];
    direct.viewer_addresses(&json!({"id": 3, "addresses": ["127.0.0.1:9"]}));
    direct.viewer_addresses(&json!({"id": 4, "addresses": seen}));

    phone.receive(KIND_PROBE).await;
    phone.send(KIND_PROBE, b"12345678").await;
    assert_eq!(phone.receive(KIND_PROBE_ACK).await, b"12345678");
    phone.send(KIND_SESSION, &hello).await;
    let ack = phone.receive(KIND_SESSION).await;
    assert_eq!(decode_packet(&ack).unwrap().0.kind, PacketKind::HelloAck);
    assert_eq!(session.roam_count(), 1);

    // The relay delivers old packets late. They must not pull the session back.
    for _ in 0..5 {
        let ping = encode_packet(PacketKind::Ping, 0, token, &[0; 8]);
        relay.send_to(&ping, address).await.unwrap();
        session_reply(&relay).await;
        phone.send(KIND_SESSION, &ping).await;
        phone.receive(KIND_SESSION).await;
    }
    assert_eq!(session.roam_count(), 1);

    // Going back to Tailscale is a Hello from the old address.
    relay.send_to(&hello, address).await.unwrap();
    session_reply(&relay).await;
    assert_eq!(session.roam_count(), 2);
    drop(direct);
    session.close().await;
    server.abort();
}

#[tokio::test]
async fn google_is_asked_only_when_needed() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (first, a) = stun_server(0).await;
    let (second, b) = stun_server(1).await;
    assert_eq!(
        public_addresses(&socket, first, second, false).await.len(),
        1
    );
    let both = public_addresses(&socket, first, second, true).await;
    assert_eq!(both.len(), 2);
    assert!(port_varies(&both));
    a.abort();
    let _ = a.await;
    let fallback = public_addresses(&socket, first, second, false).await;
    assert_eq!(fallback.len(), 1);
    b.abort();
}

#[tokio::test]
async fn a_direct_tailscale_path_contacts_nobody() {
    let (outgoing, mut messages) = mpsc::channel(8);
    let session = "127.0.0.1:9".parse().unwrap();
    let start = json!({"id":1});
    let _direct = DirectPath::start_with(
        &start,
        session,
        async { false },
        outgoing,
        &["must-not-be-resolved.invalid:1"],
        &[],
    )
    .unwrap();
    let answer = tokio::time::timeout(Duration::from_millis(200), messages.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer["reason"], "already-direct");
    assert!(answer.get("key").is_none());
}

/// A backlog longer than one batch must arrive whole.
#[tokio::test]
async fn a_backlog_passes_through_without_losing_packets() {
    let session = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = session.local_addr().unwrap();
    let mut keys = [0; KEY * 2];
    keys[KEY..].fill(1);
    let outer = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut phone = Phone {
        socket: bind("127.0.0.1:0".parse().unwrap()).unwrap(),
        opener: Opener::new(&keys[..KEY]).unwrap(),
        sealer: Sealer::new(&keys[KEY..]).unwrap(),
        host: outer.local_addr().unwrap(),
    };
    let (_viewer, addresses) = mpsc::channel(1);
    let count = BATCH as u8 * 2 + 2;
    // The tunnel starts with every packet already waiting.
    for index in 0..count {
        phone.send(KIND_SESSION, &[index]).await;
    }
    let tunnel = tokio::spawn(async move { run(outer, address, &keys, false, addresses).await });
    let mut buf = [0; 16];
    let mut through = None;
    for index in 0..count {
        let (len, from) = tokio::time::timeout(Duration::from_secs(2), session.recv_from(&mut buf))
            .await
            .expect("lost on the way in")
            .unwrap();
        assert_eq!(buf[..len], [index]);
        through = Some(from);
    }
    // This test has one thread, so the tunnel cannot read until all are sent.
    for index in 0..count {
        session.try_send_to(&[index], through.unwrap()).unwrap();
    }
    for index in 0..count {
        assert_eq!(phone.receive(KIND_SESSION).await, [index]);
    }
    tunnel.abort();
}

/// Gaming video at 60 fps: 50 Mbps with a 400 KB keyframe each second. Compares
/// the session's packets sent straight to a viewer and through the tunnel.
/// `cargo test --release --features udp direct_tunnel_gaming -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark"]
async fn bench_direct_tunnel_gaming() {
    const PACKET: usize = 1187;
    let host = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let address = host.local_addr().unwrap();
    let mut keys = [0; KEY * 2];
    keys[KEY..].fill(1);
    let outer = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut phone = Phone {
        socket: bind("127.0.0.1:0".parse().unwrap()).unwrap(),
        opener: Opener::new(&keys[..KEY]).unwrap(),
        sealer: Sealer::new(&keys[KEY..]).unwrap(),
        host: outer.local_addr().unwrap(),
    };
    let (_viewer, addresses) = mpsc::channel(1);
    let tunnel = tokio::spawn(async move { run(outer, address, &keys, false, addresses).await });
    phone.send(KIND_SESSION, b"hello").await;
    let mut buf = [0; 2048];
    let (_, through) = host.recv_from(&mut buf).await.unwrap();
    let plain = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let straight = plain.local_addr().unwrap();
    let start = Instant::now();
    let receive = |start: Instant, stamp: &[u8]| {
        let sent = u64::from_le_bytes(stamp[..8].try_into().unwrap());
        (start.elapsed().as_nanos() as u64 - sent) / 1_000
    };
    // The tunnel goes first. It would close during ten silent seconds.
    for (name, target) in [("tunnel", through), ("straight", straight)] {
        let sender = host.clone();
        let send = tokio::spawn(async move {
            let mut frames = tokio::time::interval(Duration::from_micros(16_667));
            let mut sent = 0_usize;
            for frame in 0..600 {
                frames.tick().await;
                let bytes = if frame % 60 == 0 { 400_000 } else { 100_000 };
                // The session paces a frame over most of its interval.
                for part in 0..bytes / PACKET {
                    let mut packet = [0; PACKET];
                    packet[..8].copy_from_slice(&(start.elapsed().as_nanos() as u64).to_le_bytes());
                    sender.send_to(&packet, target).await.unwrap();
                    sent += 1;
                    if part % 16 == 15 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
            }
            sent
        });
        let mut delays = Vec::new();
        let mut pinged = Instant::now();
        while let Ok(delay) = tokio::time::timeout(Duration::from_millis(500), async {
            if name == "straight" {
                plain.recv_from(&mut buf).await.unwrap();
                receive(start, &buf)
            } else {
                loop {
                    // The phone's pings keep the tunnel open.
                    if pinged.elapsed() > Duration::from_millis(250) {
                        pinged = Instant::now();
                        phone.send(KIND_PROBE, &[]).await;
                    }
                    let (len, _) = phone.socket.recv_from(&mut buf).await.unwrap();
                    if let Some(packet) = phone.opener.open(&mut buf[..len])
                        && packet.kind == KIND_SESSION
                    {
                        break receive(start, packet.payload);
                    }
                }
            }
        })
        .await
        {
            delays.push(delay);
        }
        let sent = send.await.unwrap();
        delays.sort_unstable();
        let at = |p: usize| delays[(delays.len() - 1) * p / 100];
        println!(
            "[direct-tunnel] {name}: sent={sent} lost={} p50={}us p95={}us p99={}us",
            sent - delays.len(),
            at(50),
            at(95),
            at(99)
        );
    }
    tunnel.abort();
}
