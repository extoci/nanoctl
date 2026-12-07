//! Loopback peers exercise the real session and protocol without OS input.
use super::*;

#[tokio::test]
async fn failed_hello_sends_do_not_create_or_invalidate_a_sample() {
    let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let sender = bind_udp_for_target(receiver.local_addr().unwrap())
        .await
        .unwrap();
    let mut sample = HelloRttSample::default();
    let oversized = vec![0; 65_536];
    send_udp_hello(&sender, &oversized, &mut sample).await;
    assert!(sample.first_sent.is_none());
    assert!(!sample.retransmitted);
    let packet = encode_udp_packet(UdpPacketKind::Hello, 0, 7, &[]);
    send_udp_hello(&sender, &packet, &mut sample).await;
    assert!(sample.ack(Instant::now()).is_some());
    send_udp_hello(&sender, &oversized, &mut sample).await;
    assert!(sample.ack(Instant::now()).is_some());
    send_udp_hello(&sender, &packet, &mut sample).await;
    assert!(sample.ack(Instant::now()).is_none());
}

// No Pong is returned. Every RttReport must therefore come from HelloAck.
async fn exercise_handshake(hellos: usize, flags: u8, disconnect_before_ack: bool) {
    exercise_handshake_with_ack_delay(hellos, flags, disconnect_before_ack, Duration::ZERO).await;
}

async fn exercise_handshake_with_ack_delay(
    hellos: usize,
    flags: u8,
    disconnect_before_ack: bool,
    ack_delay: Duration,
) {
    const TOKEN: u64 = 0x0102_0304_0506_0708;
    let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = udp.local_addr().unwrap().port();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (command_tx, command_rx) = async_channel::bounded(8);
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let start = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&start).unwrap()["type"],
            "udp-start"
        );
        ws.send(Message::Text(
            serde_json::json!({
                "type": "hello", "sessionId": "handshake-test",
                "host": { "hostName": "test", "platform": "macos", "version": "test",
                    "displays": [], "remoteInput": true, "udpTransport": true,
                    "viewer": { "mayControl": true },
                    "capabilities": { "protocolVersion": 2, "codecs": ["h264"],
                        "displays": [], "systemAudio": false } },
                "udp": { "address": "127.0.0.1", "port": port,
                    "token": format!("{TOKEN:016x}"), "codec": "h264", "audio": false }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let mut buf = [0; 2048];
        let mut received = 0;
        let mut reports = 0;
        let mut acknowledged_at = None;
        loop {
            let (len, remote) =
                tokio::time::timeout(Duration::from_secs(3), udp.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
            let (header, _) = decode_udp_packet(&buf[..len]).unwrap();
            assert_eq!(header.token, TOKEN);
            match header.kind {
                UdpPacketKind::Hello => {
                    received += 1;
                    if received >= hellos {
                        if disconnect_before_ack {
                            command_tx.send(Command::Disconnect).await.unwrap();
                            break;
                        }
                        if acknowledged_at.is_none() {
                            // The wrong token must not grant UDP admission.
                            udp.send_to(
                                &encode_udp_packet(UdpPacketKind::HelloAck, 0, TOKEN + 1, &[]),
                                remote,
                            )
                            .await
                            .unwrap();
                            tokio::time::sleep(ack_delay).await;
                            acknowledged_at = Some(Instant::now());
                        }
                        // A retry can already be queued when the Ack is sent.
                        // Echo the same Ack, as the real host does, without
                        // restarting the grace observation window.
                        udp.send_to(
                            &encode_udp_packet(UdpPacketKind::HelloAck, flags, TOKEN, &[]),
                            remote,
                        )
                        .await
                        .unwrap();
                    }
                }
                UdpPacketKind::RttReport => reports += 1,
                UdpPacketKind::KeyframeReq => {
                    let elapsed = acknowledged_at.unwrap().elapsed();
                    if flags & UDP_CAP_CONNECTED_KEYFRAME != 0 {
                        assert!(
                            elapsed >= Duration::from_millis(700),
                            "negotiated startup grace lost"
                        );
                    } else {
                        assert!(
                            elapsed < Duration::from_millis(500),
                            "legacy host needs an immediate request"
                        );
                    }
                    // Legacy KeyframeReq precedes the initial report. Wait for Ping,
                    // which is sent only after the startup report opportunity.
                    if flags & UDP_CAP_CONNECTED_KEYFRAME != 0 {
                        command_tx.send(Command::Disconnect).await.unwrap();
                        break;
                    }
                }
                UdpPacketKind::Ping if flags & UDP_CAP_CONNECTED_KEYFRAME == 0 => {
                    command_tx.send(Command::Disconnect).await.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert!(received >= hellos);
        if !disconnect_before_ack {
            // Every Hello observed here came from a successful loopback send.
            // A retry invalidates the seed even if it races with the first Ack.
            assert_eq!(reports, usize::from(received == 1));
        }
        while let Some(message) = ws.next().await {
            if matches!(message.unwrap(), Message::Close(_)) {
                break;
            }
        }
    });
    let endpoint = Endpoint::parse(&format!("http://{address}"), true).unwrap();
    let (sender, events_rx) = async_channel::unbounded();
    let events = SessionEvents {
        session_id: 91,
        sender,
    };
    let mut gamepad = SessionTask(None);
    let mut resume = ResumeState::default();
    let reason = tokio::time::timeout(
        Duration::from_secs(5),
        connect_once(
            &endpoint,
            &events,
            &HostSettings {
                codec: Some("h264".into()),
                ..Default::default()
            },
            &command_rx,
            &mut gamepad,
            &mut FailedCodecs::default(),
            &mut resume,
            1,
            SIGNALING_STAGE_TIMEOUT,
            UDP_HANDSHAKE_TIMEOUT,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(reason, "Disconnected");
    let mut input_ready = false;
    while let Ok(event) = events_rx.try_recv() {
        input_ready |= matches!(
            event,
            AppEvent::Session {
                event: Event::InputReady,
                ..
            }
        );
    }
    assert_eq!(input_ready, !disconnect_before_ack);
    assert_eq!(resume.token.is_some(), !disconnect_before_ack);
    assert!(gamepad.0.is_none());
    peer.await.unwrap();
}

#[tokio::test]
async fn negotiated_flags_and_rtt_reports_follow_hello_count() {
    exercise_handshake(1, UDP_CAP_CONNECTED_KEYFRAME, false).await;
}

#[tokio::test]
async fn repeated_hellos_preserve_flags_and_do_not_seed_rtt() {
    exercise_handshake(3, UDP_CAP_CONNECTED_KEYFRAME, false).await;
}

#[tokio::test]
async fn legacy_ack_preserves_immediate_keyframe_and_rtt_accounting() {
    exercise_handshake(1, 0, false).await;
}

#[tokio::test]
async fn disconnect_during_repeated_hellos_never_admits_input() {
    exercise_handshake(3, UDP_CAP_CONNECTED_KEYFRAME, true).await;
}

#[tokio::test]
async fn negotiated_ack_allows_hello_retries_already_in_flight() {
    exercise_handshake_with_ack_delay(
        1,
        UDP_CAP_CONNECTED_KEYFRAME,
        false,
        Duration::from_millis(40),
    )
    .await;
}
