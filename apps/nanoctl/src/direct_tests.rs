use super::*;

const TOKEN: u64 = 0x1122_3344_5566_7788;

fn packet(body: &[u8]) -> Vec<u8> {
    [&[1, 2][..], &TOKEN.to_le_bytes(), body].concat()
}

async fn receive(socket: &UdpSocket) -> Vec<u8> {
    let mut buf = [0; 2048];
    let len = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf))
        .await
        .expect("a packet")
        .unwrap();
    buf[..len].to_vec()
}

/// The host's end of the tunnel: answers probes and echoes session packets.
async fn host(socket: UdpSocket, mut sealer: Sealer, mut opener: Opener) {
    let mut buf = [0; 2048];
    let mut out = Vec::new();
    while let Ok((len, from)) = socket.recv_from(&mut buf).await {
        let Some(packet) = opener.open(&mut buf[..len]) else {
            continue;
        };
        match packet.kind {
            KIND_PROBE => sealer.seal(KIND_PROBE_ACK, packet.payload, &mut out),
            KIND_SESSION => sealer.seal(KIND_SESSION, packet.payload, &mut out),
            _ => continue,
        }
        let _ = socket.send_to(&out, from).await;
    }
}

/// An address of this computer that is not loopback, like a Tailscale one.
fn network_ip() -> Option<Ipv4Addr> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("192.0.2.1:9").ok()?;
    match probe.local_addr().ok()? {
        SocketAddr::V4(at) if !at.ip().is_loopback() => Some(*at.ip()),
        _ => None,
    }
}

#[tokio::test]
async fn the_session_moves_to_a_faster_path_and_back_when_it_goes_silent() {
    let home = UdpSocket::bind((network_ip().unwrap_or(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    socket.connect(home.local_addr().unwrap()).await.unwrap();

    let far = bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let hosts = vec![far.local_addr().unwrap()];
    let (down, up) = ([1; KEY], [2; KEY]);
    let host = tokio::spawn(host(
        far,
        Sealer::new(&down).unwrap(),
        Opener::new(&up).unwrap(),
    ));
    let (ready, found) = mpsc::channel(1);
    let (lost, mut gone) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        carry(
            bind((Ipv4Addr::UNSPECIFIED, 0).into()).unwrap(),
            bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap(),
            hosts,
            TOKEN,
            Sealer::new(&up).unwrap(),
            Opener::new(&down).unwrap(),
            &ready,
            &mut gone,
        )
        .await;
    });
    let mut path = Path::new(
        home.local_addr().unwrap(),
        TOKEN,
        packet(b"hello"),
        None::<fn(String) -> bool>,
    );
    path.search = Some(Search {
        answers: mpsc::channel(1).0,
        ready: found,
        lost,
        task,
    });
    path.round_trip(160);

    tokio::time::timeout(Duration::from_secs(5), path.follow(&socket))
        .await
        .expect("a path");
    assert!(path.is_direct());
    // The greeting came back through the tunnel, not from Tailscale's address.
    assert_eq!(receive(&socket).await, packet(b"hello"));
    path.greeted();
    socket.send(&packet(b"input")).await.unwrap();
    assert_eq!(receive(&socket).await, packet(b"input"));

    host.abort();
    let now = Instant::now() + SILENCE + Duration::from_millis(1);
    path.keep(&socket, now, now).await;
    assert!(path.is_direct(), "the host was just heard");
    path.keep(&socket, now, now - SILENCE - Duration::from_millis(1))
        .await;
    assert!(!path.is_direct());
    assert_eq!(receive(&home).await, packet(b"hello"));
}

#[test]
fn a_small_gain_is_not_worth_a_move() {
    let ms = Duration::from_millis;
    assert!(worth_moving(ms(40), Some(160)));
    assert!(!worth_moving(ms(150), Some(160)));
    assert!(worth_moving(ms(150), None));
    assert_eq!(median(&[700, 160, 158]), Some(160));
}
